// Guards for the two languages (docs/development.md「怎么加一条界面文字」):
// - the Chinese and English dictionaries have the same keys (tsc) and the same placeholders;
// - no Chinese outside the dictionaries in src/ (tests and the allowlist excepted);
// - no tr() / trx() at module level (evaluated before the dictionary loads, and stale after
//   the language changes).
import fs from "node:fs";
import path from "node:path";

import ts from "typescript";
import { afterEach, describe, expect, it, vi } from "vitest";

import { ALLOWLIST } from "./allowlist";
import en from "./en";
import { fill, initialLang, joinSentences, lang, setDict, tr } from "./index";
import zh from "./zh";

const CJK = /[　-〿一-鿿＀-￯]/;

/** `\uXXXX`, `\u{…}` or `&#x…;` / `&#…;` in a literal's source that stands for Chinese (a regex
 * keeps its escapes in `text`; writing a character as an escape must not get it past the scan). */
function escapedCjk(source: string): boolean {
  for (const m of source.matchAll(/\\u\{([0-9a-f]+)\}|\\u([0-9a-f]{4})|&#x([0-9a-f]+);|&#(\d+);/gi)) {
    const cp = m[4] ? Number(m[4]) : parseInt(m[1] ?? m[2] ?? m[3], 16);
    if (cp <= 0x10ffff && CJK.test(String.fromCodePoint(cp))) return true;
  }
  return false;
}
const SRC = path.resolve(__dirname, "..");
const ROOT = path.resolve(SRC, "..");

/** `{name}` and `{name, plural, …}` placeholders at the top level of a text. */
export function placeholders(text: string): string[] {
  const out = new Set<string>();
  let depth = 0;
  for (let i = 0; i < text.length; i++) {
    if (text[i] === "{") {
      if (depth === 0) {
        const m = /^([A-Za-z_]\w*)[},]/.exec(text.slice(i + 1));
        if (m) out.add(m[1]);
      }
      depth++;
    } else if (text[i] === "}") depth = Math.max(0, depth - 1);
  }
  return [...out].sort();
}

function sourceFiles(dir: string, out: string[] = []): string[] {
  for (const f of fs.readdirSync(dir)) {
    const p = path.join(dir, f);
    if (fs.statSync(p).isDirectory()) {
      if (p === path.join(SRC, "i18n", "zh") || f === "__fixtures__" || f === "__snapshots__") continue;
      sourceFiles(p, out);
    } else if (/\.tsx?$/.test(f) && !/\.test\.tsx?$/.test(f) && !/\.d\.ts$/.test(f)) out.push(p);
  }
  return out;
}

function parse(file: string) {
  return ts.createSourceFile(file, fs.readFileSync(file, "utf8"), ts.ScriptTarget.Latest, true, file.endsWith("x") ? ts.ScriptKind.TSX : ts.ScriptKind.TS);
}

/** Words only Chinese needs; the code skips them when empty. Each says why. */
const EMPTY_IN_ENGLISH: Record<string, string> = {
  "mongo.pageSuffix": "Chinese wraps the page number (第 3 页); English only has the prefix (Page 3)",
};

describe("dictionaries", () => {
  it("have the same placeholders in both languages, and no Chinese in English", () => {
    const bad: string[] = [];
    for (const [ns, entries] of Object.entries(zh as unknown as Record<string, Record<string, string>>)) {
      const enNs = (en as unknown as Record<string, Record<string, string>>)[ns];
      expect(enNs, `namespace ${ns} missing in English`).toBeDefined();
      expect(Object.keys(enNs).sort()).toEqual(Object.keys(entries).sort());
      for (const [k, z] of Object.entries(entries)) {
        const e = enNs[k];
        if (placeholders(z).join() !== placeholders(e).join()) bad.push(`${ns}.${k}: ${JSON.stringify(z)} vs ${JSON.stringify(e)}`);
        if (CJK.test(e)) bad.push(`${ns}.${k}: English has Chinese: ${e}`);
        if (!e.trim() && z.trim() && !(`${ns}.${k}` in EMPTY_IN_ENGLISH)) bad.push(`${ns}.${k}: English is empty`);
      }
    }
    expect(bad).toEqual([]);
  });

  it("never put a space after a Chinese full stop (1.11.0)", () => {
    const bad: string[] = [];
    for (const [ns, entries] of Object.entries(zh as unknown as Record<string, Record<string, string>>)) {
      for (const [k, z] of Object.entries(entries)) if (/[。！？] +\S/.test(z)) bad.push(`${ns}.${k}: ${z}`);
    }
    expect(bad).toEqual([]);
    expect(joinSentences(["连不上。", "请检查。"])).toBe("连不上。请检查。");
    expect(joinSentences(["Can’t connect.", "Check it."])).toBe("Can’t connect. Check it.");
    expect(joinSentences(["", "a", "", "b"])).toBe("a b");
  });

  it("fill placeholders and plurals", () => {
    expect(fill("{n, plural, one {# row} other {# rows}} left", { n: 1 }).join("")).toBe("1 row left");
    expect(fill("{n, plural, one {# row} other {# rows}}", { n: "1,234" }).join("")).toBe("1,234 rows");
    // "1+" (one row loaded, more on the server) is more than one.
    expect(fill("{n, plural, one {# row} other {# rows}}", { n: "1+" }).join("")).toBe("1+ rows");
    expect(fill("{a} and {b} {not a name} {x}", { a: "A", b: 2 }).join("")).toBe("A and 2 {not a name} {x}");
  });

  it("switch language at run time", () => {
    setDict("en", en);
    expect(lang()).toBe("en");
    expect(tr("common.cancel")).toBe("Cancel");
    setDict("zh", zh);
    expect(tr("common.cancel")).toBe("取消");
  });
});

describe("escaped Chinese", () => {
  it("is found however it is written", () => {
    for (const src of ['"\\u6f0f"', "`\\u{7ffb}`", "/[\\u4e00-\\u9fff]/", "&#x6f0f;", "&#28431;", "/[\\uFF0C]/"]) expect(escapedCjk(src), src).toBe(true);
    for (const src of ['"\\u00e9"', "/\\u{1F600}/", "&amp;", '"plain"']) expect(escapedCjk(src), src).toBe(false);
  });
});

describe("source", () => {
  const files = sourceFiles(SRC).filter((f) => !f.startsWith(path.join(SRC, "i18n") + path.sep) || f.endsWith("index.ts"));

  it("has no Chinese outside the dictionaries", () => {
    const allowed = new Set(ALLOWLIST.map((a) => `${a.file}\u0000${a.text}`));
    const found: string[] = [];
    for (const file of files) {
      const sf = parse(file);
      const rel = path.relative(ROOT, file);
      const visit = (n: ts.Node) => {
        if (
          ts.isStringLiteral(n) || ts.isNoSubstitutionTemplateLiteral(n) || ts.isTemplateHead(n) || ts.isTemplateMiddle(n) ||
          ts.isTemplateTail(n) || ts.isJsxText(n) || ts.isRegularExpressionLiteral(n)
        ) {
          if ((CJK.test(n.text) || escapedCjk(n.getText())) && !allowed.has(`${rel}\u0000${n.text}`)) {
            const line = sf.getLineAndCharacterOfPosition(n.getStart()).line + 1;
            found.push(`${rel}:${line}: ${n.text.slice(0, 80)}`);
          }
        }
        ts.forEachChild(n, visit);
      };
      visit(sf);
    }
    expect(found).toEqual([]);
  });

  // 1.15.1: the app is DBCubby. The old name reaches the window only from the backend
  // (src-tauri/src/renamed.rs, OLD_NAME), so nothing here needs to say it.
  it("never says the app's old name", () => {
    const found: string[] = [];
    for (const file of [...sourceFiles(SRC), ...sourceFiles(path.join(SRC, "i18n", "zh"))]) {
      const visit = (n: ts.Node) => {
        if ((ts.isStringLiteralLike(n) || ts.isTemplateHead(n) || ts.isTemplateMiddle(n) || ts.isTemplateTail(n) || ts.isJsxText(n)) && /\bdb client/i.test(n.text)) {
          found.push(`${path.relative(ROOT, file)}: ${n.text.slice(0, 80)}`);
        }
        ts.forEachChild(n, visit);
      };
      visit(parse(file));
    }
    expect(found).toEqual([]);
    for (const f of ["index.html", "src-tauri/tauri.conf.json", "scripts/release.sh"]) expect(fs.readFileSync(path.join(ROOT, f), "utf8"), f).not.toMatch(/\bdb client/i);
  });

  it("keeps every allowlist entry in use and explained", () => {
    for (const a of ALLOWLIST) {
      expect(a.reason.length, `${a.file}: ${a.text}`).toBeGreaterThan(10);
      const text = fs.readFileSync(path.join(ROOT, a.file), "utf8");
      expect(text.includes(a.text) || text.includes(JSON.stringify(a.text).slice(1, -1)), `${a.file} no longer has ${a.text}`).toBe(true);
    }
  });

  it("never calls tr() at module level", () => {
    const found: string[] = [];
    for (const file of files) {
      const sf = parse(file);
      const visit = (n: ts.Node, inFn: boolean) => {
        if (ts.isFunctionLike(n) || ts.isClassStaticBlockDeclaration(n) || ts.isPropertyDeclaration(n)) inFn = true;
        if (!inFn && ts.isCallExpression(n) && ts.isIdentifier(n.expression) && (n.expression.text === "tr" || n.expression.text === "trx")) {
          found.push(`${path.relative(ROOT, file)}:${sf.getLineAndCharacterOfPosition(n.getStart()).line + 1}`);
        }
        ts.forEachChild(n, (c) => visit(c, inFn));
      };
      visit(sf, false);
    }
    expect(found).toEqual([]);
  });
});

describe("initialLang", () => {
  afterEach(() => vi.unstubAllGlobals());
  const storage = (v: string | null) => ({ getItem: () => v });

  it("prefers a switch made in this run over the language injected at launch", () => {
    vi.stubGlobal("__DBC_LANG__", "zh");
    vi.stubGlobal("sessionStorage", storage("en"));
    expect(initialLang()).toBe("en");
  });

  it("uses the injected language, then the browser's", () => {
    vi.stubGlobal("sessionStorage", storage(null));
    vi.stubGlobal("__DBC_LANG__", "en");
    expect(initialLang()).toBe("en");
    vi.stubGlobal("__DBC_LANG__", undefined);
    vi.stubGlobal("navigator", { language: "zh-Hans-CN" });
    expect(initialLang()).toBe("zh");
    vi.stubGlobal("navigator", { language: "fr-FR" });
    expect(initialLang()).toBe("en");
  });
});
