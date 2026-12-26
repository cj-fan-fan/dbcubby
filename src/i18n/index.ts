// UI language (1.10.0). Every text people see comes from the dictionaries in ./zh and ./en
// (one file per area, the same keys in both). Only the current language is loaded; the other
// one is fetched when the user switches.
//
//   tr("common.cancel")                         → "取消" / "Cancel"
//   tr("query.rowsAffected", { count: "1,234" }) → "影响 1,234 行" / "1,234 rows affected"
//   trx("ai.pressKey", { key: <kbd>⌘I</kbd> })   → React nodes, for elements inside a sentence
//
// Placeholders are `{name}`; English may use `{name, plural, one {# row} other {# rows}}`.
// Never call tr() at module level (a constant evaluated at import): the language can change
// while the app runs, and the dictionary is not loaded yet when modules are evaluated.
// docs/development.md「怎么加一条界面文字」 has the steps; docs/i18n-glossary.md the words.
import { createElement, Fragment, type ReactNode, useSyncExternalStore } from "react";

import { WINDOWS } from "@/lib/platform";
import type ZhDict from "./zh";

export type Lang = "zh" | "en";
export type LangPref = "system" | "zh" | "en";

type Dict = typeof ZhDict;
type Ns = keyof Dict;
export type Key = { [N in Ns]: `${N & string}.${keyof Dict[N] & string}` }[Ns];
type Text<K extends string> = K extends `${infer N}.${infer R}`
  ? N extends Ns
    ? R extends keyof Dict[N]
      ? Dict[N][R]
      : never
    : never
  : never;
type NotName = " " | ":" | '"' | "'" | "{" | "-" | "(" | "." | "$" | "*" | "/" | "[" | "<" | "=";
/** `name` of `{name}` / `{name, plural, …}`; other braces (`{ status: 1 }`) are not placeholders. */
type Name<P extends string> = P extends `${infer A},${string}` ? Name<A> : P extends "" | `${string}${NotName}${string}` ? never : P;
type Names<S> = S extends `${string}{${infer P}}${infer Rest}` ? Name<P> | Names<Rest> : never;
/** The placeholder names of a key's text. */
export type Params<K extends Key> = Names<Text<K>>;
/** Keys whose text has no placeholders (for tables of labels). */
export type PlainKey = { [K in Key]: [Params<K>] extends [never] ? K : never }[Key];
export type Args<K extends Key, V> = [Params<K>] extends [never] ? [] : [Record<Params<K>, V>];

type Loaded = Record<string, Record<string, string>>;

const loaders: Record<Lang, () => Promise<{ default: unknown }>> = {
  zh: () => import("./zh"),
  en: () => import("./en"),
};

let current: Lang = "zh";
let dict: Loaded | null = null;
const cache: Partial<Record<Lang, Loaded>> = {};
const listeners = new Set<() => void>();

/** The language of the page's first render (set by the app before its scripts run). */
export function initialLang(): Lang {
  // A switch in this run (Settings → General) outlives a reload; the injected value is from launch.
  let switched: string | null = null;
  try {
    switched = sessionStorage.getItem("dbc.lang");
  } catch {
    // no storage (tests)
  }
  if (switched === "zh" || switched === "en") return switched;
  const injected = (globalThis as { __DBC_LANG__?: string }).__DBC_LANG__;
  if (injected === "zh" || injected === "en") return injected;
  const nav = typeof navigator !== "undefined" ? navigator.language : "";
  return /^zh\b/i.test(nav) ? "zh" : "en";
}

/** Loads a language's dictionary (if needed) and makes it current. */
export async function loadLang(lang: Lang): Promise<void> {
  let d = cache[lang];
  if (!d) {
    d = (await loaders[lang]()).default as Loaded;
    if (WINDOWS) {
      const { forWindows, winTexts } = await import("./win");
      d = forWindows(d, await winTexts(lang));
    }
  }
  cache[lang] = d;
  setDict(lang, d);
}

/** Makes `d` the current dictionary and re-renders whatever follows the language. */
export function setDict(lang: Lang, d: unknown) {
  cache[lang] = d as Loaded;
  current = lang;
  dict = d as Loaded;
  if (typeof document !== "undefined") document.documentElement.lang = lang === "zh" ? "zh-Hans" : "en";
  for (const l of listeners) l();
}

export function lang(): Lang {
  return current;
}

/** BCP 47 tag for Intl (numbers, dates, sorting). */
export function locale(): string {
  return current === "zh" ? "zh-CN" : "en-US";
}

/** The current language, for components that must re-render when it changes. */
export function useLang(): Lang {
  return useSyncExternalStore(
    (cb) => {
      listeners.add(cb);
      return () => listeners.delete(cb);
    },
    () => current,
    () => current,
  );
}

function lookup(key: string): string {
  const dot = key.indexOf(".");
  const text = dict?.[key.slice(0, dot)]?.[key.slice(dot + 1)];
  if (text === undefined) {
    if (import.meta.env.DEV) console.error(`i18n: no text for "${key}"${dict ? "" : " (dictionary not loaded yet)"}`);
    return key;
  }
  return text;
}

/** A key's text in the current language with its placeholders filled. */
export function tr<K extends Key>(key: K, ...args: Args<K, string | number | null | undefined | false>): string {
  const text = lookup(key);
  const params = args[0] as Record<string, string | number | null | undefined | false> | undefined;
  return params ? fill(text, params).join("") : text;
}

/** Sentences as one text: nothing after a full-width stop (`。`, `！`, `？`, `；`, `：`), one
 * space otherwise. Chinese never puts a space after `。` (1.11.0). */
export function joinSentences(parts: readonly string[]): string {
  let out = "";
  for (const p of parts) {
    if (!p) continue;
    out += out && !/[\u3002\uFF01\uFF1F\uFF1B\uFF1A\uFF0C\u3001\uFF09\u300D\u300F\u2026]$/.test(out) ? ` ${p}` : p;
  }
  return out;
}

/** Like tr(), but placeholders may be React nodes (a <kbd>, a link, a bold name). */
export function trx<K extends Key>(key: K, params: Record<Params<K>, ReactNode>): ReactNode {
  const parts = fill(lookup(key), params as Record<string, ReactNode>);
  return createElement(Fragment, null, ...parts.map((p, i) => (typeof p === "object" && p !== null ? createElement(Fragment, { key: i }, p) : p)));
}

/** Any text key at run time (keys built from data: `tr(dynKey(\`agent.level_${level}\`))`). */
export function dynKey(key: string): Key {
  return key as Key;
}

/**
 * Splits `text` at its placeholders: `{name}` becomes the parameter, `{n, plural, one {…}
 * other {…}}` the branch for the number (`#` in it is the number). Unknown names and other
 * braces stay as written.
 */
export function fill<V>(text: string, params: Record<string, V>): (string | V)[] {
  const out: (string | V)[] = [];
  let buf = "";
  let i = 0;
  while (i < text.length) {
    const open = text.indexOf("{", i);
    if (open < 0) break;
    buf += text.slice(i, open);
    const m = /^([A-Za-z_]\w*)([},])/.exec(text.slice(open + 1, open + 64));
    if (m && Object.prototype.hasOwnProperty.call(params, m[1])) {
      const v = params[m[1]];
      if (m[2] === "}") {
        if (v === null || v === undefined || v === false) buf += "";
        else if (typeof v === "string" || typeof v === "number") buf += String(v);
        else {
          if (buf) out.push(buf);
          buf = "";
          out.push(v);
        }
        i = open + 1 + m[0].length;
        continue;
      }
      const p = plural(text, open + 1 + m[1].length, String(v));
      if (p) {
        buf += p.text;
        i = p.end;
        continue;
      }
    }
    buf += "{";
    i = open + 1;
  }
  buf += text.slice(i);
  if (buf || out.length === 0) out.push(buf);
  return out;
}

/** `, plural, one {…} other {…}}` starting at `at` (the comma): the branch and where it ends. */
function plural(text: string, at: number, value: string): { text: string; end: number } | null {
  const head = /^,\s*plural\s*,/.exec(text.slice(at));
  if (!head) return null;
  let i = at + head[0].length;
  const branches: Record<string, string> = {};
  for (;;) {
    while (/\s/.test(text[i] ?? "")) i++;
    if (text[i] === "}") break;
    const sel = /^[=\w]+/.exec(text.slice(i));
    if (!sel) return null;
    i += sel[0].length;
    while (/\s/.test(text[i] ?? "")) i++;
    if (text[i] !== "{") return null;
    let depth = 1;
    const from = ++i;
    while (i < text.length && depth > 0) {
      if (text[i] === "{") depth++;
      else if (text[i] === "}") depth--;
      i++;
    }
    if (depth !== 0) return null;
    branches[sel[0]] = text.slice(from, i - 1);
  }
  const n = Number(value.replace(/[,\s]/g, ""));
  const chosen = n === 1 ? (branches.one ?? branches["=1"] ?? branches.other) : (branches.other ?? branches.one);
  if (chosen === undefined) return null;
  return { text: chosen.replace(/#/g, value), end: i + 1 };
}
