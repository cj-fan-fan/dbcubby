/**
 * The SQL editor's tokenizer, shared by JOIN completion, the column completion of CTEs and
 * subqueries, the check for dangerous statements and placeholder detection. Not a parser:
 * it only knows what makes text code or not code, per dialect:
 *
 * - all: `'…'` strings (`''` escapes), `--` and `/* *\/` comments, quoted identifiers;
 * - MySQL: `#` comments, backslash escapes, `"…"` strings (default SQL mode), `` `…` ``
 *   identifiers, `/*! … *\/` executable comments (their content is code), `@var` / `@@var`,
 *   `:=` assignment;
 * - PostgreSQL: `$$` / `$tag$` bodies, `E'…'` escapes, nested block comments, `::` casts,
 *   `$1` placeholders, `?` / `?|` / `?&` operators (jsonb), `[…]` subscripts and slices;
 * - SQLite: `[…]` identifiers, `?` / `?NNN` / `:name` placeholders;
 * - generic (the default, used by completion): like the old JOIN tokenizer — `#` comments,
 *   backslash escapes, `"…"` / `` `…` `` / `[…]` identifiers.
 */
import type { Dialect } from "./sql";

export type TokenKind =
  /** Bare word: keyword or identifier (`up` is its upper-case form). */
  | "word"
  /** Quoted identifier ("…", `…`, […]); `text` is the name without quotes. */
  | "ident"
  | "string"
  | "number"
  /** `. , ( ) ;` and `[ ]` (subscripts). */
  | "punct"
  /** Any other operator character run (`=`, `<>`, `::`, `:=`, `||`…). */
  | "op"
  /** Placeholder: `?`, `?3`, `:name`, `$1`. */
  | "param"
  /** MySQL user / system variable: `@x`, `@@sql_mode`. */
  | "var";

export interface Token {
  kind: TokenKind;
  /** Identifier text without quotes; strings and others as written. */
  text: string;
  /** Upper-case `text` for words; same as `text` for punctuation and operators. */
  up: string;
  /** Quoted identifier (kept for the JOIN completion's checks). */
  quoted: boolean;
  from: number;
  to: number;
}

const WORD_START = /[\p{L}_]/u;
const WORD_CHAR = /[\p{L}\p{N}_$]/u;
const DIGIT = /[0-9]/;
const OP_CHARS = "+-*/<>=~!@#%^&|`?:";

/** Tokens of `src` (strings, comments and whitespace are not code; strings come back as tokens). */
export function tokenizeSql(src: string, dialect: Dialect = "generic"): Token[] {
  const mysql = dialect === "mysql";
  const pg = dialect === "postgres";
  const lite = dialect === "sqlite";
  const generic = dialect === "generic";
  const backslash = mysql || generic;
  const out: Token[] = [];
  const n = src.length;
  let i = 0;
  // MySQL `/*! … */`: inside one, the closing `*/` is skipped like a comment.
  let execComment = false;
  // PostgreSQL `[…]` depth: `a[1:n]` is a slice, not a `:n` placeholder.
  let brackets = 0;
  const push = (kind: TokenKind, from: number, to: number, text = src.slice(from, to)) =>
    out.push({ kind, text, up: kind === "word" ? text.toUpperCase() : text, quoted: kind === "ident", from, to });

  while (i < n) {
    const c = src[i];
    const d = src[i + 1];
    if (c === " " || c === "\n" || c === "\t" || c === "\r" || c === "\f" || c === "\v") {
      i++;
    } else if (c === "-" && d === "-") {
      // PostgreSQL's lexer also ends a `--` comment at a lone `\r` (what follows is code);
      // MySQL and SQLite only at `\n`.
      while (i < n && src[i] !== "\n" && !(pg && src[i] === "\r")) i++;
    } else if (c === "#" && (mysql || generic)) {
      while (i < n && src[i] !== "\n") i++;
    } else if (c === "/" && d === "*") {
      if (mysql && src[i + 2] === "!") {
        i += 3;
        while (i < n && DIGIT.test(src[i])) i++;
        execComment = true;
        continue;
      }
      i = skipBlockComment(src, i, pg);
    } else if (execComment && c === "*" && d === "/") {
      execComment = false;
      i += 2;
    } else if (c === "'" || ((c === "E" || c === "e") && d === "'" && pg)) {
      const start = i;
      const esc = backslash || c !== "'";
      i = skipString(src, c === "'" ? i : i + 1, "'", esc);
      push("string", start, i);
    } else if (c === '"' && mysql) {
      const start = i;
      i = skipString(src, i, '"', true);
      push("string", start, i);
    } else if (c === '"' || c === "`" || (c === "[" && (lite || generic))) {
      const close = c === "[" ? "]" : c;
      const start = i;
      let text = "";
      i++;
      while (i < n) {
        if (src[i] === close && src[i + 1] === close && close !== "]") {
          text += close;
          i += 2;
        } else if (src[i] === close) break;
        else text += src[i++];
      }
      i = Math.min(i + 1, n);
      push("ident", start, i, text);
    } else if (c === "$" && pg) {
      if (DIGIT.test(d ?? "")) {
        const start = i;
        i++;
        while (i < n && DIGIT.test(src[i])) i++;
        push("param", start, i);
        continue;
      }
      // `$tag$ … $tag$`
      const m = /^\$([A-Za-z_\u0080-￿][A-Za-z0-9_\u0080-￿]*)?\$/.exec(src.slice(i, i + 64));
      if (m) {
        const start = i;
        const end = src.indexOf(m[0], i + m[0].length);
        i = end < 0 ? n : end + m[0].length;
        push("string", start, i);
      } else {
        push("op", i, i + 1);
        i++;
      }
    } else if (DIGIT.test(c) || (c === "." && DIGIT.test(d ?? ""))) {
      const start = i;
      if (c === "0" && (d === "x" || d === "X")) {
        i += 2;
        while (i < n && /[0-9a-fA-F]/.test(src[i])) i++;
      } else {
        while (i < n && DIGIT.test(src[i])) i++;
        if (src[i] === "." && src[i + 1] !== ".") {
          i++;
          while (i < n && DIGIT.test(src[i])) i++;
        }
        if ((src[i] === "e" || src[i] === "E") && /[0-9+-]/.test(src[i + 1] ?? "")) {
          i += 2;
          while (i < n && DIGIT.test(src[i])) i++;
        }
      }
      // `1abc` is a word in MySQL (identifiers may start with digits); keep it whole.
      if (i < n && WORD_CHAR.test(src[i]) && !(src[i] === "$" && pg)) {
        while (i < n && WORD_CHAR.test(src[i])) i++;
        push("word", start, i);
      } else push("number", start, i);
    } else if (WORD_START.test(c) || (c === "$" && !pg)) {
      const start = i;
      i++;
      while (i < n && WORD_CHAR.test(src[i])) i++;
      push("word", start, i);
    } else if (c === "." || c === "," || c === "(" || c === ")" || c === ";") {
      push("punct", i, i + 1);
      i++;
    } else if (c === "[" || c === "]") {
      if (c === "[") brackets++;
      else brackets = Math.max(0, brackets - 1);
      push("punct", i, i + 1);
      i++;
    } else if (c === "@" && mysql) {
      const start = i;
      i++;
      if (src[i] === "@") i++;
      if (src[i] === "'" || src[i] === '"' || src[i] === "`") i = skipString(src, i, src[i], src[i] !== "`");
      else while (i < n && (WORD_CHAR.test(src[i]) || src[i] === ".")) i++;
      push("var", start, i);
    } else if (c === "?" && !pg) {
      const start = i;
      i++;
      if (lite) while (i < n && DIGIT.test(src[i])) i++;
      push("param", start, i);
    } else if (c === ":" && d !== ":" && d !== "=" && src[i - 1] !== ":" && WORD_START.test(d ?? "") && !(pg && brackets > 0)) {
      const start = i;
      i += 2;
      while (i < n && WORD_CHAR.test(src[i])) i++;
      push("param", start, i);
    } else if (OP_CHARS.includes(c)) {
      const start = i;
      i++;
      // One run of operator characters, but never into a comment or a placeholder.
      while (i < n && OP_CHARS.includes(src[i])) {
        if ((src[i] === "-" && src[i + 1] === "-") || (src[i] === "/" && src[i + 1] === "*")) break;
        if (src[i] === "?" && !pg) break;
        if (src[i] === "#" && (mysql || generic)) break;
        if (src[i] === ":" && WORD_START.test(src[i + 1] ?? "") && src[i - 1] !== ":") break;
        i++;
      }
      push("op", start, i);
    } else {
      push("op", i, i + 1);
      i++;
    }
  }
  return out;
}

function skipBlockComment(src: string, i: number, nested: boolean): number {
  const n = src.length;
  let depth = 0;
  while (i < n) {
    if (src[i] === "/" && src[i + 1] === "*") {
      depth++;
      i += 2;
      if (!nested && depth > 1) depth = 1;
    } else if (src[i] === "*" && src[i + 1] === "/") {
      depth--;
      i += 2;
      if (depth <= 0) return i;
    } else i++;
  }
  return n;
}

/** End (exclusive) of the quoted text starting at `i` (the opening quote). */
function skipString(src: string, i: number, q: string, backslash: boolean): number {
  const n = src.length;
  i++;
  while (i < n) {
    const c = src[i];
    if (backslash && c === "\\") i += 2;
    else if (c === q && src[i + 1] === q) i += 2;
    else if (c === q) return i + 1;
    else i++;
  }
  return n;
}

/** Index of the token closing the parenthesis opened at `open` (or `toks.length`). */
export function closingParen(toks: Token[], open: number): number {
  let depth = 0;
  for (let k = open; k < toks.length; k++) {
    const t = toks[k];
    if (t.kind !== "punct") continue;
    if (t.text === "(") depth++;
    else if (t.text === ")" && --depth === 0) return k;
  }
  return toks.length;
}

/** A word token that is `kw` (upper case). */
export const isKw = (t: Token | undefined, kw: string): boolean => !!t && t.kind === "word" && t.up === kw;
