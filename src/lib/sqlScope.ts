/**
 * Column completion for CTEs and subqueries (SQL editor): after `name.` where `name` is a CTE,
 * a derived table's alias (`FROM (SELECT …) s`) or a table's alias in any nested query, the
 * columns it has. CTE column lists `WITH t(x, y)` win over the body; a recursive CTE has the
 * columns of its first SELECT; `SELECT *` / `t.*` expand to the columns behind them (tables
 * from the completion schema, other CTEs and subqueries, at any depth).
 *
 * Pure functions over one statement's text, on the shared tokenizer: strings and comments
 * never count. Not a parser — enough structure to find FROM items and select lists.
 */
import type { Dialect } from "./sql";
import { type Token, tokenizeSql } from "./sqlTokens";

/** Columns of a real table, by its dotted name as written (`[schema, name]` or `[name]`). */
export type TableColumns = (parts: string[]) => string[] | null;

export interface ScopeCompletion {
  /** Offset (in the statement) where the column name being typed starts. */
  from: number;
  /** The CTE or derived table (`cte` / `subquery`) or a table (`table`) behind the qualifier. */
  source: "cte" | "subquery" | "table";
  columns: string[];
}

/** Ends a select list (at depth 0). */
const LIST_END = new Set(
  "FROM INTO WHERE GROUP HAVING ORDER LIMIT OFFSET UNION INTERSECT EXCEPT WINDOW FETCH FOR QUALIFY RETURNING".split(" "),
);
/** Ends a FROM clause (at depth 0). */
const FROM_END = new Set(
  "WHERE GROUP HAVING ORDER LIMIT OFFSET UNION INTERSECT EXCEPT WINDOW FETCH FOR QUALIFY RETURNING SET INTO".split(" "),
);
/** Words that are never an alias. */
const RESERVED = new Set(
  (
    "SELECT FROM WHERE JOIN INNER LEFT RIGHT FULL OUTER CROSS NATURAL STRAIGHT_JOIN ON USING AS GROUP ORDER BY " +
    "HAVING LIMIT OFFSET UNION INTERSECT EXCEPT AND OR NOT WINDOW LATERAL SET VALUES INTO UPDATE DELETE INSERT " +
    "RETURNING FOR WITH FETCH QUALIFY USE FORCE IGNORE INDEX PARTITION TABLESAMPLE CASE WHEN THEN ELSE END " +
    "DISTINCT ALL IS NULL IN LIKE BETWEEN EXISTS ONLY"
  ).split(" "),
);

const isName = (t: Token | undefined): t is Token =>
  !!t && (t.kind === "ident" || (t.kind === "word" && !RESERVED.has(t.up)));
const isWord = (t: Token | undefined, w: string) => !!t && t.kind === "word" && t.up === w;
const isP = (t: Token | undefined, p: string) => !!t && t.kind === "punct" && t.text === p;
const key = (s: string) => s.toLowerCase();

interface Cte {
  cols: string[] | null;
  /** Token range of the body (inside the parentheses). */
  body: [number, number];
  env: Env;
}

interface Env {
  parent: Env | null;
  ctes: Map<string, Cte>;
}

interface FromItem {
  alias: string | null;
  /** Dotted table name (`null` for derived tables and table functions). */
  name: string[] | null;
  derived: [number, number] | null;
  /** Column aliases: `(…) s(a, b)`. */
  cols: string[] | null;
}

class Scope {
  /** Matching parenthesis of each `(` / `)` token (-1 for other tokens). */
  private match: Int32Array;
  private busy = new Set<string>();

  constructor(
    private toks: Token[],
    private tables: TableColumns,
  ) {
    this.match = new Int32Array(toks.length).fill(-1);
    const stack: number[] = [];
    toks.forEach((t, i) => {
      if (t.kind !== "punct") return;
      if (t.text === "(") stack.push(i);
      else if (t.text === ")" && stack.length) {
        const o = stack.pop()!;
        this.match[o] = i;
        this.match[i] = o;
      }
    });
    // Unclosed parentheses (the statement is being typed) run to the end.
    for (const o of stack) this.match[o] = toks.length;
  }

  /** Index after the token at `i`, skipping a whole parenthesised group. */
  private step(i: number): number {
    return isP(this.toks[i], "(") ? this.match[i] + 1 : i + 1;
  }

  private names(a: number, b: number): string[] {
    const out: string[] = [];
    for (let i = a; i < b; i++) if (isName(this.toks[i]) || this.toks[i].kind === "word") out.push(this.toks[i].text);
    return out;
  }

  /** `WITH [RECURSIVE] n [(cols)] AS [NOT] [MATERIALIZED] (body), …` at `i`. */
  parseWith(i: number, end: number, parent: Env): { env: Env; next: number } {
    const env: Env = { parent, ctes: new Map() };
    const t = this.toks;
    let j = i + 1;
    if (isWord(t[j], "RECURSIVE")) j++;
    while (j < end && (isName(t[j]) || t[j]?.kind === "word")) {
      const name = t[j].text;
      j++;
      let cols: string[] | null = null;
      if (isP(t[j], "(")) {
        cols = this.names(j + 1, this.match[j]);
        j = this.match[j] + 1;
      }
      if (!isWord(t[j], "AS")) break;
      j++;
      if (isWord(t[j], "NOT")) j++;
      if (isWord(t[j], "MATERIALIZED")) j++;
      if (!isP(t[j], "(")) break;
      env.ctes.set(key(name), { cols, body: [j + 1, Math.min(this.match[j], end)], env });
      j = this.match[j] + 1;
      if (!isP(t[j], ",")) break;
      j++;
    }
    return { env, next: j };
  }

  lookup(env: Env | null, name: string): Cte | null {
    for (let e = env; e; e = e.parent) {
      const c = e.ctes.get(key(name));
      if (c) return c;
    }
    return null;
  }

  /** Columns a query in `[a, b)` produces (its first SELECT's). */
  queryColumns(a: number, b: number, env: Env): string[] | null {
    const t = this.toks;
    if (isP(t[a], "(")) return this.queryColumns(a + 1, Math.min(this.match[a], b), env);
    if (isWord(t[a], "WITH")) {
      const w = this.parseWith(a, b, env);
      return this.queryColumns(w.next, b, w.env);
    }
    if (!isWord(t[a], "SELECT")) return null;
    const sel = this.select(a, b);
    const items = this.fromItems(sel.from[0], sel.from[1]);
    const out: string[] = [];
    for (const [s, e] of sel.items) {
      const n = e - s;
      const last = t[e - 1];
      if (n === 1 && last.kind === "op" && last.text === "*") {
        for (const it of items) out.push(...(this.itemColumns(it, env) ?? []));
      } else if (n === 3 && last.text === "*" && isP(t[s + 1], ".")) {
        const it = this.findItem(items, t[s].text);
        if (it) out.push(...(this.itemColumns(it, env) ?? []));
      } else if (n === 1 && isName(last)) {
        out.push(last.text);
      } else if (n >= 2 && isName(last)) {
        const before = t[e - 2];
        // `x AS y`, `f(x) y`, `t.col`; not `a + b` or `CASE … END`.
        const literal = before.kind === "string" || before.kind === "number";
        if (literal || isWord(before, "AS") || isP(before, ".") || isP(before, ")") || isName(before)) {
          out.push(last.text);
        }
      }
    }
    return out;
  }

  /** The select list items and the FROM clause range of the SELECT at `a`. */
  select(a: number, b: number): { items: [number, number][]; from: [number, number] } {
    const t = this.toks;
    let i = a + 1;
    for (;;) {
      if (isWord(t[i], "DISTINCT") && isWord(t[i + 1], "ON") && isP(t[i + 2], "(")) i = this.match[i + 2] + 1;
      else if (t[i]?.kind === "word" && /^(DISTINCT|ALL|DISTINCTROW|HIGH_PRIORITY|STRAIGHT_JOIN|SQL_\w+)$/.test(t[i].up)) i++;
      else if (isWord(t[i], "TOP") && t[i + 1]?.kind === "number") i += 2;
      else break;
    }
    const items: [number, number][] = [];
    let start = i;
    while (i < b && !(t[i].kind === "word" && LIST_END.has(t[i].up)) && !isP(t[i], ";")) {
      if (isP(t[i], ",")) {
        if (i > start) items.push([start, i]);
        start = i + 1;
        i++;
      } else i = this.step(i);
    }
    i = Math.min(i, b);
    if (i > start) items.push([start, i]);
    // FROM may follow INTO (MySQL `SELECT … INTO @x FROM t`).
    while (i < b && !isWord(t[i], "FROM") && !(t[i].kind === "word" && FROM_END.has(t[i].up) && t[i].up !== "INTO")) i = this.step(i);
    if (!isWord(t[i], "FROM")) return { items, from: [i, i] };
    const fs = i + 1;
    i = fs;
    while (i < b && !(t[i].kind === "word" && FROM_END.has(t[i].up)) && !isP(t[i], ";")) i = this.step(i);
    return { items, from: [fs, Math.min(i, b)] };
  }

  /** Items of a FROM clause: tables, derived tables, table functions; JOIN conditions skipped. */
  fromItems(a: number, b: number): FromItem[] {
    const t = this.toks;
    const out: FromItem[] = [];
    let i = a;
    while (i < b) {
      while (isWord(t[i], "LATERAL") || isWord(t[i], "ONLY")) i++;
      if (i >= b) break;
      let item: FromItem | null = null;
      if (isP(t[i], "(")) {
        const close = Math.min(this.match[i], b);
        const first = t[i + 1];
        if (isWord(first, "SELECT") || isWord(first, "WITH") || isWord(first, "VALUES") || isP(first, "(")) {
          // A parenthesised join `((a JOIN b) JOIN c)` has its items inside.
          if (isP(first, "(") && !this.startsQuery(i + 1)) out.push(...this.fromItems(i + 1, close));
          else item = { alias: null, name: null, derived: [i + 1, close], cols: null };
        } else out.push(...this.fromItems(i + 1, close));
        i = close + 1;
      } else if (isName(t[i]) || t[i].kind === "word") {
        const parts = [t[i].text];
        i++;
        while (isP(t[i], ".") && t[i + 1] && (isName(t[i + 1]) || t[i + 1].kind === "word")) {
          parts.push(t[i + 1].text);
          i += 2;
        }
        if (isP(t[i], "(")) {
          // A table function: an alias, but no known columns.
          i = this.match[i] + 1;
          item = { alias: null, name: null, derived: null, cols: null };
        } else item = { alias: null, name: parts, derived: null, cols: null };
      }
      if (item) {
        if (isWord(t[i], "AS")) i++;
        if (isName(t[i])) {
          item.alias = t[i].text;
          i++;
          if (isP(t[i], "(")) {
            item.cols = this.names(i + 1, this.match[i]);
            i = this.match[i] + 1;
          }
        }
        out.push(item);
      }
      // Up to the next item: `,` or a JOIN (ON / USING conditions skipped).
      while (i < b && !isP(t[i], ",") && !isWord(t[i], "JOIN") && !isWord(t[i], "STRAIGHT_JOIN")) i = this.step(i);
      i++;
    }
    return out;
  }

  private startsQuery(i: number): boolean {
    const t = this.toks[i];
    if (isP(t, "(")) return this.startsQuery(i + 1);
    return isWord(t, "SELECT") || isWord(t, "WITH") || isWord(t, "VALUES");
  }

  findItem(items: FromItem[], q: string): FromItem | null {
    const k = key(q);
    return (
      items.find((it) => it.alias !== null && key(it.alias) === k) ??
      items.find((it) => it.alias === null && it.name !== null && key(it.name[it.name.length - 1]) === k) ??
      null
    );
  }

  itemColumns(it: FromItem, env: Env): string[] | null {
    if (it.cols && it.cols.length) return it.cols;
    if (it.derived) return this.guard(`d${it.derived[0]}`, () => this.queryColumns(it.derived![0], it.derived![1], env));
    if (!it.name) return null;
    if (it.name.length === 1) {
      const cte = this.lookup(env, it.name[0]);
      if (cte) return this.cteColumns(cte);
    }
    return this.tables(it.name);
  }

  cteColumns(cte: Cte): string[] | null {
    if (cte.cols && cte.cols.length) return cte.cols;
    return this.guard(`c${cte.body[0]}`, () => this.queryColumns(cte.body[0], cte.body[1], cte.env));
  }

  /** A recursive CTE's `SELECT * FROM itself` would loop: such a reference has no columns. */
  private guard(id: string, f: () => string[] | null): string[] | null {
    if (this.busy.has(id)) return null;
    this.busy.add(id);
    try {
      return f();
    } finally {
      this.busy.delete(id);
    }
  }

  /** What `q.` means at token `at` (innermost query first, then the enclosing ones). */
  resolve(q: string, at: number): Omit<ScopeCompletion, "from"> | null {
    const t = this.toks;
    // Parentheses enclosing `at`, outermost first.
    const open: number[] = [];
    for (let i = 0; i < at; i++) {
      if (!isP(t[i], "(")) continue;
      if (this.match[i] > at) open.push(i);
      else i = this.match[i];
    }
    // Each level's range and the CTEs visible in it.
    const levels: { a: number; b: number; env: Env; child: number }[] = [];
    let env: Env = { parent: null, ctes: new Map() };
    const ranges: [number, number][] = [[0, t.length], ...open.map((o): [number, number] => [o + 1, this.match[o]])];
    ranges.forEach(([a, b], n) => {
      let s = a;
      if (isWord(t[s], "EXPLAIN")) while (s < b && !isWord(t[s], "WITH") && !isWord(t[s], "SELECT")) s++;
      if (isWord(t[s], "WITH")) env = this.parseWith(s, b, env).env;
      levels.push({ a, b, env, child: n + 1 < ranges.length ? ranges[n + 1][0] - 1 : at });
    });
    for (let n = levels.length - 1; n >= 0; n--) {
      const { a, b, env: e, child } = levels[n];
      // The SELECT (of a UNION…) holding the cursor, or the nested query it is in.
      let sel = -1;
      for (let i = a; i < b && i <= child; i = this.step(i)) {
        if (isWord(t[i], "SELECT")) sel = i;
        if (this.match[i] > child && isP(t[i], "(")) break;
      }
      if (sel < 0) continue;
      const { from } = this.select(sel, b);
      const it = this.findItem(this.fromItems(from[0], from[1]), q);
      if (!it) continue;
      const columns = this.itemColumns(it, e);
      if (!columns) return null;
      const cte = !it.derived && it.name?.length === 1 && this.lookup(e, it.name[0]);
      return { source: it.derived ? "subquery" : cte ? "cte" : "table", columns };
    }
    // `WITH t AS (…) SELECT t.` before its FROM is typed.
    const cte = this.lookup(levels[levels.length - 1].env, q);
    const columns = cte && this.cteColumns(cte);
    return columns ? { source: "cte", columns } : null;
  }
}

/**
 * The columns after `qualifier.` at `cursor` (an offset in `sql`, one statement), or `null`
 * when the cursor is not after a qualifier or it names nothing known.
 */
export function scopeCompletion(sql: string, cursor: number, dialect: Dialect, tables: TableColumns): ScopeCompletion | null {
  const toks = tokenizeSql(sql, dialect);
  let k = -1;
  for (let i = toks.length - 1; i >= 0; i--) {
    if (toks[i].to <= cursor) {
      k = i;
      break;
    }
  }
  if (k < 0) return null;
  let from: number;
  let qi: number;
  const last = toks[k];
  if (isP(last, ".") && last.to === cursor) {
    from = cursor;
    qi = k - 1;
  } else if ((last.kind === "word" || last.kind === "ident") && last.to === cursor && isP(toks[k - 1], ".")) {
    from = last.from;
    qi = k - 2;
  } else return null;
  const q = toks[qi];
  if (!q || !(q.kind === "word" || q.kind === "ident") || isP(toks[qi - 1], ".")) return null;
  const r = new Scope(toks, tables).resolve(q.text, qi);
  if (!r || r.columns.length === 0) return null;
  return { from, source: r.source, columns: [...new Set(r.columns)] };
}
