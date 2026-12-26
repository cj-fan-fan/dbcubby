// SQL statement splitting for "run statement at cursor", "run selection" and "run all".
//
// Per dialect it knows what the database's own command-line client knows:
// - all: quotes, quoted identifiers, `--` and `/* */` comments;
// - MySQL: `#` comments, backslash escapes, `/*! … */` executable comments (kept as code) and
//   client-side `DELIMITER $$` lines, which change the statement terminator until the next
//   `DELIMITER` line (procedures, functions, triggers, events);
// - PostgreSQL: `$$` / `$tag$` bodies, nested block comments, `E'…'` escapes, and
//   `CREATE FUNCTION|PROCEDURE … BEGIN ATOMIC … END` bodies (the psql rule, CASE … END included);
// - SQLite: `[identifiers]`, and `CREATE TRIGGER … BEGIN … END;` bodies (the rule of
//   `sqlite3_complete`: the body ends with `; END ;`).

import type { DbKind } from "./types";

export type Dialect = "mysql" | "postgres" | "sqlite" | "generic";

/**
 * Line ends as `\n` before showing SQL: a lone `\r` would show as a space, and in PostgreSQL
 * it ends a `--` comment (what follows it runs). Display only: the statement sent is unchanged.
 */
export function lineEnds(sql: string): string {
  return sql.replace(/\r\n?/g, "\n");
}

export function dialectOf(kind: DbKind | string | undefined): Dialect {
  return kind === "mysql" || kind === "postgres" || kind === "sqlite" ? kind : "generic";
}

export interface SplitOptions {
  dialect?: Dialect;
  /** MySQL: terminator in effect at the start of the text (set by an earlier DELIMITER line). */
  delimiter?: string;
}

export interface Statement {
  /** Statement text without the terminator, trimmed. */
  text: string;
  /** Offset of `text` in the source. */
  from: number;
  /** End offset of `text` in the source (exclusive). */
  to: number;
  /** End offset including the terminator, if any. */
  end: number;
}

/** A MySQL `DELIMITER xx` line: a client command, never sent to the server. */
export interface DelimiterLine {
  from: number;
  /** End of the line (exclusive, before the newline). */
  to: number;
  delimiter: string;
}

export interface ScanResult {
  statements: Statement[];
  delimiters: DelimiterLine[];
  /** Terminator in effect at the end of the text. */
  finalDelimiter: string;
}

const isWordStart = (c: string) => /[A-Za-z_\u0080-￿]/.test(c);
const isWordChar = (c: string) => /[A-Za-z0-9_$\u0080-￿]/.test(c);
const isSpace = (c: string) => c === " " || c === "\t" || c === "\n" || c === "\r" || c === "\f" || c === "\v";

/** SQLite `sqlite3_complete` states. */
const Lite = { Start: 0, Normal: 1, Explain: 2, Create: 3, Trigger: 4, Semi: 5, End: 6 } as const;
type Lite = (typeof Lite)[keyof typeof Lite];
type LiteToken = "semi" | "other" | "explain" | "create" | "temp" | "trigger" | "end";

/** Transitions of `sqlite3_complete` (whitespace and comments change nothing). */
const LITE: Record<Lite, Partial<Record<LiteToken, Lite>>> = {
  [Lite.Start]: { semi: Lite.Start, explain: Lite.Explain, create: Lite.Create },
  [Lite.Normal]: { semi: Lite.Start },
  [Lite.Explain]: { semi: Lite.Start, other: Lite.Explain, create: Lite.Create },
  [Lite.Create]: { semi: Lite.Start, temp: Lite.Create, trigger: Lite.Trigger },
  [Lite.Trigger]: { semi: Lite.Semi },
  [Lite.Semi]: { semi: Lite.Semi, end: Lite.End },
  [Lite.End]: { semi: Lite.Start },
};

export function scanSql(src: string, opts: SplitOptions = {}): ScanResult {
  const dialect = opts.dialect ?? "generic";
  const mysql = dialect === "mysql";
  const pg = dialect === "postgres";
  const lite = dialect === "sqlite";
  const n = src.length;
  const statements: Statement[] = [];
  const delimiters: DelimiterLine[] = [];
  let delim = mysql ? opts.delimiter || ";" : ";";

  // Current statement.
  let start = 0; // where the chunk starts (just after the previous terminator)
  let from = -1; // first character of the statement (leading own-line comments included)
  let leadComment = -1; // a comment on its own line before the first token
  let lastContent = -1; // end of the last token (exclusive)
  // PostgreSQL CREATE FUNCTION|PROCEDURE detection and BEGIN … END depth (psql).
  let words = 0;
  const firstWords: string[] = [];
  let depth = 0;
  // SQLite.
  let liteState: Lite = Lite.Start;

  const reset = (at: number) => {
    start = at;
    from = -1;
    leadComment = -1;
    lastContent = -1;
    words = 0;
    firstWords.length = 0;
    depth = 0;
    liteState = Lite.Start;
  };

  const content = (at: number, end: number) => {
    if (from < 0) from = leadComment >= 0 ? leadComment : at;
    lastContent = end;
  };

  const comment = (at: number) => {
    if (from >= 0 || leadComment >= 0) return;
    // Only a comment that starts its own line belongs to the next statement; one trailing
    // the previous statement on its line does not.
    const lineStart = src.lastIndexOf("\n", at - 1) + 1;
    if (lineStart >= start && src.slice(lineStart, at).trim() === "") leadComment = at;
  };

  const finish = (endText: number, endAll: number) => {
    if (from >= 0 && lastContent > from) {
      const text = src.slice(from, endText).trimEnd();
      statements.push({ text, from, to: from + text.length, end: endAll });
    }
    reset(endAll);
  };

  const pgRoutine = () =>
    firstWords[0] === "CREATE" &&
    (firstWords[1] === "FUNCTION" ||
      firstWords[1] === "PROCEDURE" ||
      (firstWords[1] === "OR" && firstWords[2] === "REPLACE" && (firstWords[3] === "FUNCTION" || firstWords[3] === "PROCEDURE")));

  const liteToken = (kind: LiteToken) => {
    const inTrigger = liteState === Lite.Trigger || liteState === Lite.Semi || liteState === Lite.End;
    liteState = LITE[liteState][kind] ?? (inTrigger ? Lite.Trigger : Lite.Normal);
  };

  // Where the next lone carriage return is, from the last search (`-1`: none left): searched
  // again only once passed, so many comments don't each look through the rest of the text.
  let nextCr = -2;

  let i = 0;
  while (i < n) {
    const c = src[i];
    const next = src[i + 1];

    // MySQL `DELIMITER xx` at the start of a line, before any token of a statement.
    if (mysql && from < 0 && (i === 0 || src[i - 1] === "\n")) {
      const m = /^[ \t]*delimiter(?:[ \t]+([^\n]*))?(?=\n|$)/i.exec(src.slice(i, src.indexOf("\n", i) < 0 ? n : src.indexOf("\n", i)));
      if (m) {
        const lineEnd = i + m[0].length;
        const token = unquoteDelimiter((m[1] ?? "").trim().split(/[ \t]/)[0] ?? "");
        const lineFrom = i + (m[0].length - m[0].trimStart().length);
        if (token) delim = token;
        delimiters.push({ from: lineFrom, to: lineEnd, delimiter: delim });
        reset(Math.min(n, lineEnd + 1));
        i = lineEnd + 1;
        continue;
      }
    }

    // Terminator. MySQL's client checks it before comments and inside words (`END$$`).
    if (mysql) {
      if (src.startsWith(delim, i)) {
        finish(i, i + delim.length);
        i += delim.length;
        continue;
      }
    } else if (c === ";") {
      if (pg && depth > 0) {
        content(i, i + 1);
        i++;
        continue;
      }
      if (lite && from >= 0) {
        liteToken("semi");
        if (liteState !== Lite.Start) {
          lastContent = i + 1;
          i++;
          continue;
        }
      }
      finish(i, i + 1);
      i++;
      continue;
    }

    if (isSpace(c)) {
      i++;
      continue;
    }

    // Comments.
    const dashComment = c === "-" && next === "-" && (!mysql || i + 2 >= n || isSpace(src[i + 2]) || src.charCodeAt(i + 2) < 32);
    if (dashComment || (mysql && c === "#")) {
      comment(i);
      // PostgreSQL also ends it at a lone carriage return (its scanner's `--[^\n\r]*`).
      let nl = src.indexOf("\n", i);
      if (pg) {
        if (nextCr !== -1 && nextCr < i) nextCr = src.indexOf("\r", i);
        if (nextCr !== -1 && (nl === -1 || nextCr < nl)) nl = nextCr;
      }
      i = nl === -1 ? n : nl;
      continue;
    }
    if (c === "/" && next === "*") {
      if (mysql && (src[i + 2] === "!" || src[i + 2] === "+")) {
        // Executable comment / optimizer hint: code for the server.
        const close = src.indexOf("*/", i + 3);
        const end = close === -1 ? n : close + 2;
        content(i, end);
        i = end;
        continue;
      }
      comment(i);
      i = skipBlockComment(src, i, pg);
      continue;
    }

    // Strings and quoted identifiers.
    if (c === "'" || c === '"' || c === "`" || (lite && c === "[")) {
      let end: number;
      if (c === "[") {
        const close = src.indexOf("]", i + 1);
        end = close === -1 ? n : close + 1;
      } else {
        const backslash =
          (mysql && c !== "`") ||
          (pg && c === "'" && (src[i - 1] === "E" || src[i - 1] === "e") && !(i >= 2 && isWordChar(src[i - 2])));
        end = skipQuoted(src, i, c, backslash);
      }
      content(i, end);
      if (lite) liteToken("other");
      i = end;
      continue;
    }

    // PostgreSQL dollar quoting (not after an identifier character: `a$1`, `$1` parameters).
    if (pg && c === "$" && !(i > 0 && isWordChar(src[i - 1]))) {
      const m = /^\$(?:[A-Za-z_\u0080-￿][A-Za-z0-9_\u0080-￿]*)?\$/.exec(src.slice(i, i + 128));
      if (m) {
        const tag = m[0];
        const close = src.indexOf(tag, i + tag.length);
        const end = close === -1 ? n : close + tag.length;
        content(i, end);
        i = end;
        continue;
      }
    }

    // Words (keywords and identifiers). MySQL scans character by character so a
    // terminator glued to a word (`END$$`, `END//`) is still seen.
    if (!mysql && isWordStart(c)) {
      let j = i + 1;
      while (j < n && isWordChar(src[j])) j++;
      const word = src.slice(i, j).toUpperCase();
      content(i, j);
      if (pg) {
        if (words < 4) firstWords.push(word);
        words++;
        if (pgRoutine()) {
          if (word === "BEGIN") depth++;
          else if (word === "CASE" && depth >= 1) depth++;
          else if (word === "END" && depth > 0) depth--;
        }
      } else if (lite) {
        liteToken(
          word === "EXPLAIN"
            ? "explain"
            : word === "CREATE"
              ? "create"
              : word === "TEMP" || word === "TEMPORARY"
                ? "temp"
                : word === "TRIGGER"
                  ? "trigger"
                  : word === "END"
                    ? "end"
                    : "other",
        );
      }
      i = j;
      continue;
    }

    content(i, i + 1);
    if (lite) liteToken("other");
    i++;
  }
  finish(n, n);
  return { statements, delimiters, finalDelimiter: delim };
}

/** `DELIMITER '$$'` and `DELIMITER $$` mean the same. */
function unquoteDelimiter(t: string): string {
  const m = /^(['"`])(.+)\1$/.exec(t);
  return m ? m[2] : t;
}

function skipBlockComment(src: string, i: number, nested: boolean): number {
  let j = i + 2;
  let level = 1;
  while (j < src.length) {
    if (src[j] === "*" && src[j + 1] === "/") {
      level--;
      j += 2;
      if (level === 0) return j;
      continue;
    }
    if (nested && src[j] === "/" && src[j + 1] === "*") {
      level++;
      j += 2;
      continue;
    }
    j++;
  }
  return src.length;
}

function skipQuoted(src: string, i: number, q: string, backslash: boolean): number {
  let j = i + 1;
  while (j < src.length) {
    const c = src[j];
    if (backslash && c === "\\") {
      j += 2;
      continue;
    }
    if (c === q) {
      if (src[j + 1] === q) {
        j += 2; // doubled quote = escaped
        continue;
      }
      return j + 1;
    }
    j++;
  }
  return src.length;
}

export function splitStatements(src: string, opts: SplitOptions = {}): Statement[] {
  return scanSql(src, opts).statements;
}

/** MySQL: the terminator in effect at `pos` (after the DELIMITER lines before it). */
export function delimiterAt(src: string, pos: number, dialect: Dialect): string {
  if (dialect !== "mysql") return ";";
  let d = ";";
  for (const line of scanSql(src.slice(0, pos), { dialect }).delimiters) d = line.delimiter;
  return d;
}

/** True if `s` has no statement (only whitespace, comments and DELIMITER lines). */
export function isBlank(s: string, opts: SplitOptions = {}): boolean {
  return splitStatements(s, opts).length === 0;
}

/**
 * The statement under the cursor. If the cursor sits in whitespace after a statement on
 * the same line (typical right after typing `;`), that statement is used; otherwise the
 * next statement, then the previous one.
 */
export function statementAt(src: string, pos: number, opts: SplitOptions = {}): Statement | null {
  return statementIn(splitStatements(src, opts), pos, (a, b) => src.slice(a, b));
}

/** [`statementAt`] over statements split earlier; `slice` reads the source text. */
export function statementIn(
  all: Statement[],
  pos: number,
  slice: (from: number, to: number) => string,
): Statement | null {
  if (all.length === 0) return null;
  for (const s of all) if (pos >= s.from && pos <= s.end) return s;
  let before: Statement | null = null;
  let after: Statement | null = null;
  for (const s of all) {
    if (s.end <= pos) before = s;
    else if (!after && s.from >= pos) after = s;
  }
  if (before && !slice(before.end, pos).includes("\n")) return before;
  return after ?? before;
}

/** 1-based line / column of an offset. */
export function lineCol(src: string, offset: number): { line: number; col: number } {
  let line = 1;
  let last = -1;
  for (let i = 0; i < offset && i < src.length; i++) {
    if (src[i] === "\n") {
      line++;
      last = i;
    }
  }
  return { line, col: offset - last };
}

/** Identifier quoting for generated SQL. */
export function quoteIdent(name: string, kind: "ansi" | "mysql" = "ansi"): string {
  const q = kind === "mysql" ? "`" : '"';
  return q + name.split(q).join(q + q) + q;
}

/**
 * MySQL: a routine / trigger / event body written without DELIMITER, which the client cuts
 * at its first semicolon. Used to explain the server's syntax error.
 */
export function looksLikeMysqlCompound(sql: string): boolean {
  return /^\s*create\s+(?:or\s+replace\s+)?(?:definer\s*=\s*\S+\s+)?(?:procedure|function|trigger|event)\b[\s\S]*\bbegin\b/i.test(
    sql,
  );
}

/**
 * MySQL: a routine / trigger body without its DELIMITER lines (the history records what the
 * server received) wrapped in DELIMITER again, so inserting and running it sends one statement.
 */
export function withDelimiter(sql: string, dialect: Dialect): string {
  if (dialect !== "mysql" || !looksLikeMysqlCompound(sql)) return sql;
  const scan = scanSql(sql, { dialect });
  if (scan.delimiters.length > 0 || scan.statements.length < 2) return sql;
  const delim = ["$$", "//", ";;"].find((d) => !sql.includes(d)) ?? "$$";
  const body = sql.trim().replace(/;\s*$/, "");
  return `DELIMITER ${delim}\n${body}${delim}\nDELIMITER ;\n`;
}
