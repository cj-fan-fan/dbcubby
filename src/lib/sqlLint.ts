/**
 * 核对 (1.9.0): rules that catch SQL which runs but answers the wrong question. No AI; works
 * on any SQL, with the database's structure (keys, nullability, row estimates, relations) and
 * MySQL's sql_mode. Not a parser: the editor's tokenizer plus the shape of SELECT … FROM …
 * JOIN … ON … WHERE … GROUP BY. When a rule cannot tell (an expression, an unknown table), it
 * says nothing; every finding should be worth reading.
 */
import { dangerOf } from "./sqlDanger";
import type { Dialect } from "./sql";
import { closingParen, isKw, type Token, tokenizeSql } from "./sqlTokens";
import { tr } from "@/i18n";

export type LintLevel = "info" | "warn" | "danger";

export const LEVEL_LABELS: Record<LintLevel, string> = { get info() { return tr("explain.info"); }, get warn() { return tr("explain.warning"); }, get danger() { return tr("lint.danger"); } };

export type LintRule =
  | "join_fanout"
  | "eq_null"
  | "not_in_null"
  | "no_where"
  | "group_by"
  | "between_date"
  | "tz_literal"
  | "big_table";

export interface Finding {
  rule: LintRule;
  level: LintLevel;
  message: string;
  detail?: string;
  /** Position in the document. */
  from: number;
  to: number;
}

export interface LintColumn {
  name: string;
  dataType: string;
  nullable: boolean;
  pk?: boolean;
  unique?: boolean;
}

export interface LintTable {
  schema: string | null;
  name: string;
  rows: number | null;
  columns: LintColumn[];
  primaryKey: string[];
  uniques: string[][];
}

export interface LintLink {
  /** `schema.table` or `table`. */
  from: string;
  fromColumns: string[];
  to: string;
  toColumns: string[];
  isVirtual: boolean;
}

export interface LintContext {
  dialect: Dialect;
  tables: LintTable[];
  links: LintLink[];
  /** MySQL `@@sql_mode`; `null` = not known (the GROUP BY rule stays quiet). */
  sqlMode: string | null;
  /** Row estimate from which a table counts as big. */
  bigTableRows: number;
}

// ---- Schema lookups ---------------------------------------------------------------------

const lc = (s: string) => s.toLowerCase();

function display(t: LintTable): string {
  return t.schema ? `${t.schema}.${t.name}` : t.name;
}

function findTable(ctx: LintContext, schema: string | null, name: string): LintTable | null {
  const n = lc(name);
  const hits = ctx.tables.filter((t) => lc(t.name) === n && (schema === null || lc(t.schema ?? "") === lc(schema)));
  if (hits.length <= 1) return hits[0] ?? null;
  // Unqualified: PostgreSQL's `public`, else the one without a schema.
  return hits.find((t) => t.schema === "public") ?? hits.find((t) => !t.schema) ?? hits[0];
}

function column(t: LintTable, name: string): LintColumn | null {
  const n = lc(name);
  return t.columns.find((c) => lc(c.name) === n) ?? null;
}

/** Column sets that identify one row of `t` (keys, unique columns, the "one" side of relations). */
function uniqueSets(t: LintTable, ctx: LintContext): string[][] {
  const out: string[][] = [];
  // The primary key as a whole: in a composite key every column is marked `pk`, and none of
  // them alone identifies a row (`order_items(order_id, line_no)`).
  const pk = t.primaryKey.length ? t.primaryKey : t.columns.filter((c) => c.pk).map((c) => c.name);
  if (pk.length) out.push(pk);
  out.push(...t.uniques.filter((u) => u.length));
  for (const c of t.columns) if (c.unique) out.push([c.name]);
  const me = lc(display(t));
  const bare = lc(t.name);
  for (const l of ctx.links) {
    const to = lc(l.to);
    if ((to === me || to === bare) && l.toColumns.length) out.push(l.toColumns);
  }
  return out.map((s) => s.map(lc));
}

// ---- Query shape --------------------------------------------------------------------------

interface Ref {
  /** Lower-case alias, else the table's own name. */
  alias: string;
  table: LintTable | null;
  /** Token index of the name. */
  at: number;
  /** Lower-case name as written (a table or CTE); empty for a derived table. */
  name: string;
}

interface Join {
  ref: Ref;
  kind: string;
  /** ON condition tokens [from, to). */
  on: [number, number] | null;
  using: string[] | null;
  /** Token index of JOIN. */
  joinAt: number;
}

interface Level {
  /** Token range [s, e). */
  s: number;
  e: number;
  /** Nested subquery ranges inside (not this level's tokens). */
  nested: [number, number][];
  refs: Ref[];
  joins: Join[];
  select: [number, number] | null;
  from: [number, number] | null;
  where: [number, number] | null;
  groupBy: [number, number] | null;
  having: [number, number] | null;
  hasLimit: boolean;
  /** The statement's own query (not a subquery). */
  top: boolean;
  /** The name of the CTE whose body this is (lower case). */
  cte?: string;
}

const CLAUSE_END = new Set([
  "WHERE",
  "GROUP",
  "HAVING",
  "ORDER",
  "LIMIT",
  "OFFSET",
  "FETCH",
  "WINDOW",
  "FOR",
  "UNION",
  "INTERSECT",
  "EXCEPT",
  "RETURNING",
  "INTO",
  "LOCK",
]);
const JOIN_WORDS = new Set(["JOIN", "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "NATURAL", "OUTER", "STRAIGHT_JOIN", "LATERAL"]);
const NOT_ALIAS = new Set([...CLAUSE_END, ...JOIN_WORDS, "ON", "USING", "SET", "AS", "TABLESAMPLE", "USE", "FORCE", "IGNORE", "PARTITION"]);

const isName = (t: Token | undefined) => !!t && (t.kind === "ident" || t.kind === "word");
const isP = (t: Token | undefined, p: string) => !!t && t.kind === "punct" && t.text === p;
const startsQuery = (t: Token | undefined) => isKw(t, "SELECT") || isKw(t, "WITH");

/** Skips a parenthesized group starting at `i` (returns the index after it). */
function skip(toks: Token[], i: number): number {
  return isP(toks[i], "(") ? closingParen(toks, i) + 1 : i + 1;
}

/** A table reference at `i`: returns the ref and the index after it. */
function readRef(toks: Token[], i: number, e: number, ctx: LintContext): { ref: Ref; next: number } | null {
  let table: LintTable | null = null;
  let at = i;
  let name = "";
  if (isKw(toks[i], "LATERAL")) i++;
  if (isP(toks[i], "(")) {
    i = closingParen(toks, i) + 1;
  } else if (isName(toks[i])) {
    at = i;
    if (isP(toks[i + 1], ".") && isName(toks[i + 2])) {
      if (isP(toks[i + 3], ".") && isName(toks[i + 4])) {
        // db.schema.table (SQL Server style) — use the last two
        table = findTable(ctx, toks[i + 2].text, toks[i + 4].text);
        name = toks[i + 4].text;
        at = i + 4;
        i += 5;
      } else {
        table = findTable(ctx, toks[i].text, toks[i + 2].text);
        name = toks[i + 2].text;
        at = i + 2;
        i += 3;
      }
    } else {
      table = findTable(ctx, null, toks[i].text);
      name = toks[i].text;
      i += 1;
    }
    // Table function: `generate_series(…)`.
    if (isP(toks[i], "(")) {
      i = closingParen(toks, i) + 1;
      table = null;
    }
  } else {
    return null;
  }
  let alias = name;
  if (isKw(toks[i], "AS") && isName(toks[i + 1])) {
    alias = toks[i + 1].text;
    i += 2;
  } else if (i < e && isName(toks[i]) && !(toks[i].kind === "word" && NOT_ALIAS.has(toks[i].up))) {
    alias = toks[i].text;
    i += 1;
  }
  // Column aliases of a derived table: `(…) AS x(a, b)`.
  if (isP(toks[i], "(")) i = closingParen(toks, i) + 1;
  // MySQL index hints.
  while ((isKw(toks[i], "USE") || isKw(toks[i], "FORCE") || isKw(toks[i], "IGNORE")) && i < e) {
    i++;
    while (i < e && !isP(toks[i], "(")) i++;
    i = skip(toks, i);
  }
  return { ref: { alias: lc(alias), table, at, name: lc(name) }, next: i };
}

/** Reads the FROM clause [s, e) into refs and joins. */
function readFrom(toks: Token[], s: number, e: number, ctx: LintContext, lv: Level) {
  let i = s;
  const first = readRef(toks, i, e, ctx);
  if (!first) return;
  lv.refs.push(first.ref);
  i = first.next;
  while (i < e) {
    const t = toks[i];
    if (isP(t, ",")) {
      const r = readRef(toks, i + 1, e, ctx);
      if (!r) return;
      lv.refs.push(r.ref);
      i = r.next;
      continue;
    }
    if (t.kind === "word" && JOIN_WORDS.has(t.up) && t.up !== "LATERAL") {
      const kindWords: string[] = [];
      while (i < e && toks[i].kind === "word" && JOIN_WORDS.has(toks[i].up) && toks[i].up !== "JOIN" && toks[i].up !== "STRAIGHT_JOIN") {
        kindWords.push(toks[i].up);
        i++;
      }
      const joinAt = i;
      if (!isKw(toks[i], "JOIN") && !isKw(toks[i], "STRAIGHT_JOIN")) return;
      i++;
      const r = readRef(toks, i, e, ctx);
      if (!r) return;
      i = r.next;
      lv.refs.push(r.ref);
      let on: [number, number] | null = null;
      let using: string[] | null = null;
      if (isKw(toks[i], "ON")) {
        const a = i + 1;
        let k = a;
        while (k < e) {
          const x = toks[k];
          if (isP(x, "(")) {
            k = closingParen(toks, k) + 1;
            continue;
          }
          if (isP(x, ",") || (x.kind === "word" && JOIN_WORDS.has(x.up) && x.up !== "OUTER")) break;
          k++;
        }
        on = [a, k];
        i = k;
      } else if (isKw(toks[i], "USING") && isP(toks[i + 1], "(")) {
        const close = closingParen(toks, i + 1);
        using = toks
          .slice(i + 2, close)
          .filter(isName)
          .map((x) => lc(x.text));
        i = close + 1;
      }
      lv.joins.push({ ref: r.ref, kind: kindWords.join(" ") || "INNER", on, using, joinAt });
      continue;
    }
    i++;
  }
}

/**
 * Queries nested deeper than this (subqueries, CTE bodies) aren't read: no one writes them, and
 * reading them would run out of stack. The levels above are still checked.
 */
const MAX_NESTING = 32;

/** Splits a SELECT (or WITH … SELECT) range into levels: itself, its set-operation parts and subqueries. */
function readLevels(toks: Token[], s: number, e: number, ctx: LintContext, top: boolean, out: Level[], depth = 0) {
  if (depth > MAX_NESTING) return;
  let i = s;
  // WITH: the CTE bodies are queries of their own.
  if (isKw(toks[i], "WITH")) {
    i++;
    if (isKw(toks[i], "RECURSIVE")) i++;
    while (i < e) {
      if (isP(toks[i], "(")) {
        const close = closingParen(toks, i);
        if (startsQuery(toks[i + 1])) {
          const before = out.length;
          readLevels(toks, i + 1, close, ctx, false, out, depth + 1);
          // `name AS (…)` / `name (cols) AS (…)` / `name AS MATERIALIZED (…)`
          let n = i - 1;
          while (n > 0 && toks[n].kind === "word" && ["AS", "MATERIALIZED", "NOT"].includes(toks[n].up)) n--;
          if (isP(toks[n], ")")) {
            let d = 0;
            for (; n > 0; n--) {
              if (isP(toks[n], ")")) d++;
              else if (isP(toks[n], "(") && --d === 0) break;
            }
            n--;
          }
          const body = out.slice(before).find((l) => l.s === i + 1);
          if (body && isName(toks[n])) body.cte = lc(toks[n].text);
        }
        i = close + 1;
        if (isP(toks[i], ",")) {
          i++;
          continue;
        }
        if (!isKw(toks[i], "AS")) break;
        continue;
      }
      if (startsQuery(toks[i])) break;
      i++;
    }
  }
  // Set operations: each side is a query of its own.
  const parts: [number, number][] = [];
  let a = i;
  for (let k = i; k < e; k++) {
    if (isP(toks[k], "(")) {
      k = closingParen(toks, k);
      continue;
    }
    const w = toks[k];
    if (w.kind === "word" && (w.up === "UNION" || w.up === "INTERSECT" || w.up === "EXCEPT")) {
      parts.push([a, k]);
      a = k + 1;
      while (isKw(toks[a], "ALL") || isKw(toks[a], "DISTINCT")) a++;
    }
  }
  parts.push([a, e]);
  const mine: Level[] = [];
  for (const [ps, pe] of parts) {
    let q = ps;
    while (isP(toks[q], "(") && q < pe) q++;
    if (q !== ps) {
      const close = closingParen(toks, ps);
      readLevels(toks, q, Math.min(close, pe), ctx, false, out, depth + 1);
      continue;
    }
    readLevel(toks, ps, pe, ctx, top, out, depth);
    mine.push(out[out.length - 1]);
  }
  // `… UNION ALL SELECT … LIMIT 10`: the LIMIT is read with the last part but limits them all.
  if (mine.length > 1 && mine[mine.length - 1].hasLimit) for (const l of mine) l.hasLimit = true;
}

function readLevel(toks: Token[], s: number, e: number, ctx: LintContext, top: boolean, out: Level[], depth: number) {
  const lv: Level = {
    s,
    e,
    nested: [],
    refs: [],
    joins: [],
    select: null,
    from: null,
    where: null,
    groupBy: null,
    having: null,
    hasLimit: false,
    top,
  };
  const marks: { kw: string; at: number }[] = [];
  for (let k = s; k < e; k++) {
    const t = toks[k];
    if (isP(t, "(")) {
      const close = closingParen(toks, k);
      if (startsQuery(toks[k + 1])) {
        lv.nested.push([k + 1, close]);
        readLevels(toks, k + 1, close, ctx, false, out, depth + 1);
      } else {
        // Parentheses of expressions may still hold subqueries (`IN (SELECT …)` is above;
        // `coalesce((SELECT …), 0)` is found here).
        for (let j = k + 1; j < close; j++) {
          if (isP(toks[j], "(") && startsQuery(toks[j + 1])) {
            const c2 = closingParen(toks, j);
            lv.nested.push([j + 1, c2]);
            readLevels(toks, j + 1, c2, ctx, false, out, depth + 1);
            j = c2;
          }
        }
      }
      k = close;
      continue;
    }
    if (t.kind !== "word") continue;
    if (t.up === "SELECT" || t.up === "FROM" || t.up === "WHERE" || t.up === "HAVING") marks.push({ kw: t.up, at: k });
    else if ((t.up === "GROUP" || t.up === "ORDER") && isKw(toks[k + 1], "BY")) marks.push({ kw: t.up, at: k });
    else if (t.up === "LIMIT" || t.up === "FETCH" || t.up === "TOP" || t.up === "OFFSET" || t.up === "WINDOW" || t.up === "FOR" || t.up === "INTO")
      marks.push({ kw: t.up, at: k });
  }
  const end = (idx: number) => (idx + 1 < marks.length ? marks[idx + 1].at : e);
  marks.forEach((m, idx) => {
    const after = m.kw === "GROUP" || m.kw === "ORDER" ? m.at + 2 : m.at + 1;
    const range: [number, number] = [after, end(idx)];
    if (m.kw === "SELECT" && !lv.select) lv.select = range;
    else if (m.kw === "FROM" && !lv.from) lv.from = range;
    else if (m.kw === "WHERE") lv.where = range;
    else if (m.kw === "GROUP") lv.groupBy = range;
    else if (m.kw === "HAVING") lv.having = range;
    else if (m.kw === "LIMIT" || m.kw === "FETCH" || m.kw === "TOP") lv.hasLimit = true;
  });
  if (lv.from) readFrom(toks, lv.from[0], lv.from[1], ctx, lv);
  out.push(lv);
}

// ---- Column references -------------------------------------------------------------------

interface ColRef {
  qualifier: string | null;
  name: string;
  /** Token range [from, to]. */
  a: number;
  b: number;
}

/** A column reference ending at token `b` (`x`, `t.x`, `s.t.x`). */
function colEndingAt(toks: Token[], b: number): ColRef | null {
  const t = toks[b];
  if (!isName(t) || (t.kind === "word" && KEYWORDS.has(t.up))) return null;
  if (isP(toks[b - 1], ".") && isName(toks[b - 2])) {
    return { qualifier: lc(toks[b - 2].text), name: t.text, a: isP(toks[b - 3], ".") ? b - 4 : b - 2, b };
  }
  return { qualifier: null, name: t.text, a: b, b };
}

/** A column reference starting at token `a`. */
function colStartingAt(toks: Token[], a: number): ColRef | null {
  const t = toks[a];
  if (!isName(t) || (t.kind === "word" && KEYWORDS.has(t.up))) return null;
  if (isP(toks[a + 1], "(")) return null; // function call
  if (isP(toks[a + 1], ".") && isName(toks[a + 2])) {
    if (isP(toks[a + 3], ".") && isName(toks[a + 4])) return { qualifier: lc(toks[a + 2].text), name: toks[a + 4].text, a, b: a + 4 };
    if (isP(toks[a + 3], "(")) return null;
    return { qualifier: lc(t.text), name: toks[a + 2].text, a, b: a + 2 };
  }
  return { qualifier: null, name: t.text, a, b: a };
}

const KEYWORDS = new Set([
  "SELECT", "FROM", "WHERE", "AND", "OR", "NOT", "NULL", "IS", "IN", "BETWEEN", "LIKE", "ILIKE", "AS", "ON", "JOIN",
  "GROUP", "BY", "ORDER", "HAVING", "LIMIT", "OFFSET", "CASE", "WHEN", "THEN", "ELSE", "END", "DISTINCT", "ALL",
  "EXISTS", "TRUE", "FALSE", "INTERVAL", "DATE", "TIMESTAMP", "TIME", "CAST", "ASC", "DESC", "UNION", "WITH",
  "SET", "UPDATE", "DELETE", "INSERT", "INTO", "VALUES", "CURRENT_DATE", "CURRENT_TIMESTAMP", "NOW", "ANY", "SOME",
]);

interface Resolved {
  ref: Ref;
  table: LintTable;
  column: LintColumn;
}

function resolve(c: ColRef, lv: { refs: Ref[] }): Resolved | null {
  if (c.qualifier) {
    const ref = lv.refs.find((r) => r.alias === c.qualifier) ?? lv.refs.find((r) => r.table && lc(r.table.name) === c.qualifier);
    if (!ref?.table) return null;
    const column = columnOf(ref.table, c.name);
    return column ? { ref, table: ref.table, column } : null;
  }
  const hits: Resolved[] = [];
  for (const ref of lv.refs) {
    if (!ref.table) {
      // A derived table might have it: cannot tell.
      return null;
    }
    const column = columnOf(ref.table, c.name);
    if (column) hits.push({ ref, table: ref.table, column });
  }
  return hits.length === 1 ? hits[0] : null;
}

function columnOf(t: LintTable, name: string) {
  return column(t, name);
}

// ---- Literals ------------------------------------------------------------------------------

function stringValue(t: Token | undefined): string | null {
  if (!t || t.kind !== "string") return null;
  const m = /^[A-Za-z]*'([\s\S]*)'$/.exec(t.text) ?? /^"([\s\S]*)"$/.exec(t.text);
  return m ? m[1] : null;
}

/** A string literal at `i`, maybe after `DATE` / `TIMESTAMP`; returns its value and the index after it. */
function literalAt(toks: Token[], i: number): { value: string; next: number; typed: string | null } | null {
  let typed: string | null = null;
  // `CAST('…' AS date)`
  if (isKw(toks[i], "CAST") && isP(toks[i + 1], "(") && stringValue(toks[i + 2]) !== null && isKw(toks[i + 3], "AS") && isName(toks[i + 4])) {
    const close = closingParen(toks, i + 1);
    return { value: stringValue(toks[i + 2])!, next: close + 1, typed: toks[i + 4].up };
  }
  if (isKw(toks[i], "DATE") || isKw(toks[i], "TIMESTAMP")) {
    typed = toks[i].up;
    i++;
  }
  const v = stringValue(toks[i]);
  if (v === null) return null;
  let next = i + 1;
  // `'2024-01-01'::date`
  if (toks[next]?.kind === "op" && toks[next].text === "::" && isName(toks[next + 1])) {
    typed = toks[next + 1].up;
    next += 2;
  }
  return { value: v, next, typed };
}

const DATE_ONLY = /^\d{4}-\d{2}-\d{2}$/;
const DATE_TIME_NO_ZONE = /^\d{4}-\d{2}-\d{2}([ T]\d{2}:\d{2}(:\d{2}(\.\d+)?)?)?$/;
const isTimestampType = (t: string) => /timestamp|datetime/i.test(t);
const isTzType = (t: string) => /with time zone|timestamptz/i.test(t) && !/without time zone/i.test(t);

// ---- Rules ---------------------------------------------------------------------------------

interface Emit {
  (rule: LintRule, level: LintLevel, message: string, a: number, b: number, detail?: string): void;
}

function owned(lv: Level, k: number): boolean {
  if (k < lv.s || k >= lv.e) return false;
  return !lv.nested.some(([a, b]) => k >= a && k < b);
}

const AGGREGATES = new Set(["SUM", "COUNT", "AVG"]);

const ANY_AGGREGATE = /^(SUM|COUNT|AVG|MIN|MAX|BOOL_AND|BOOL_OR|STRING_AGG|ARRAY_AGG|GROUP_CONCAT|JSON_AGG|JSON_ARRAYAGG|ANY_VALUE)$/;

function hasAnyAggregate(toks: Token[], lv: Level): boolean {
  if (!lv.select) return false;
  for (let k = lv.select[0]; k < lv.select[1]; k++) {
    if (owned(lv, k) && toks[k].kind === "word" && ANY_AGGREGATE.test(toks[k].up) && isP(toks[k + 1], "(")) {
      // Window functions (`SUM(x) OVER (…)`) do not group.
      const close = closingParen(toks, k + 1);
      if (!isKw(toks[close + 1], "OVER")) return true;
    }
  }
  return false;
}

function onlyAggregates(toks: Token[], lv: Level): boolean {
  if (!lv.select || lv.groupBy) return false;
  const items = splitTop(toks, lv.select[0], lv.select[1]);
  return (
    items.length > 0 &&
    items.every(([a, b]) => {
      let k = a;
      if (isKw(toks[k], "DISTINCT")) k++;
      const t = toks[k];
      return t?.kind === "word" && /^(SUM|COUNT|AVG|MIN|MAX|BOOL_AND|BOOL_OR|STRING_AGG|ARRAY_AGG|GROUP_CONCAT|JSON_AGG)$/.test(t.up) && isP(toks[k + 1], "(") && b > k;
    })
  );
}

/** Comma-separated items of [a, b) at depth 0. */
function splitTop(toks: Token[], a: number, b: number): [number, number][] {
  const out: [number, number][] = [];
  let s = a;
  for (let k = a; k < b; k++) {
    if (isP(toks[k], "(")) {
      k = closingParen(toks, k);
      continue;
    }
    if (isP(toks[k], ",")) {
      out.push([s, k]);
      s = k + 1;
    }
  }
  if (s < b) out.push([s, b]);
  return out;
}

/** SUM / COUNT / AVG of this level: which tables each reads (DISTINCT ones are immune). */
function aggregateReads(toks: Token[], lv: Level): { fn: string; aliases: Set<string>; star: boolean }[] {
  const out: { fn: string; aliases: Set<string>; star: boolean }[] = [];
  const ranges = [lv.select, lv.having].filter(Boolean) as [number, number][];
  for (const [a, b] of ranges) {
    for (let k = a; k < b; k++) {
      const t = toks[k];
      if (!owned(lv, k) || t.kind !== "word" || !AGGREGATES.has(t.up) || !isP(toks[k + 1], "(")) continue;
      const close = closingParen(toks, k + 1);
      if (isKw(toks[k + 2], "DISTINCT")) {
        k = close;
        continue;
      }
      const aliases = new Set<string>();
      let star = false;
      for (let j = k + 2; j < close; j++) {
        if (toks[j].kind === "op" && toks[j].text === "*" && (isP(toks[j - 1], "(") || isP(toks[j - 1], "."))) star = true;
        const c = colStartingAt(toks, j);
        if (!c) continue;
        const r = resolve(c, lv);
        if (r) aliases.add(r.ref.alias);
        else if (c.qualifier) aliases.add(c.qualifier);
        j = c.b;
      }
      if (/^[0-9]$/.test(toks[k + 2]?.text ?? "") && isP(toks[k + 3], ")")) star = true;
      out.push({ fn: t.up, aliases, star });
      k = close;
    }
  }
  return out;
}

interface Edge {
  /** The earlier ref (in FROM order) and the later one. */
  a: Ref;
  b: Ref;
  colsA: Set<string>;
  colsB: Set<string>;
}

const isConst = (t: Token | undefined) => !!t && (t.kind === "string" || t.kind === "number" || t.kind === "param");

/**
 * How the tables of a level are joined: equalities between columns of two tables (ON, USING,
 * and WHERE for `FROM a, b`), and columns fixed by a constant.
 */
function joinGraph(toks: Token[], lv: Level, ctx: LintContext) {
  const fixed = new Map<Ref, Set<string>>();
  const edges = new Map<string, Edge>();
  const pairs: [Resolved, Resolved][] = [];
  const idx = (r: Ref) => lv.refs.indexOf(r);
  const fix = (r: Resolved) => {
    if (!fixed.has(r.ref)) fixed.set(r.ref, new Set());
    fixed.get(r.ref)!.add(lc(r.column.name));
  };
  const eq = (x: Resolved, y: Resolved) => {
    pairs.push([x, y]);
    if (x.ref === y.ref) return;
    const [p, q] = idx(x.ref) < idx(y.ref) ? [x, y] : [y, x];
    const key = `${idx(p.ref)}:${idx(q.ref)}`;
    let e = edges.get(key);
    if (!e) {
      e = { a: p.ref, b: q.ref, colsA: new Set(), colsB: new Set() };
      edges.set(key, e);
    }
    e.colsA.add(lc(p.column.name));
    e.colsB.add(lc(q.column.name));
  };
  const scan = (a: number, b: number) => {
    for (let k = a; k < b; k++) {
      const op = toks[k];
      if (!owned(lv, k) || op.kind !== "op" || op.text !== "=") continue;
      const left = colEndingAt(toks, k - 1);
      const right = colStartingAt(toks, k + 1);
      const rl = left ? resolve(left, lv) : null;
      const rr = right ? resolve(right, lv) : null;
      if (rl && rr) eq(rl, rr);
      else if (rl && isConst(toks[k + 1])) fix(rl);
      else if (rr && isConst(toks[k - 1])) fix(rr);
    }
  };
  for (const j of lv.joins) {
    if (j.kind.includes("CROSS") || j.kind.includes("NATURAL")) continue;
    if (j.on) scan(j.on[0], j.on[1]);
    if (j.using && j.ref.table) {
      for (const name of j.using) {
        const mine = columnOf(j.ref.table, name);
        const other = lv.refs.slice(0, idx(j.ref)).find((r) => r.table && columnOf(r.table, name));
        if (mine && other?.table) eq({ ref: other, table: other.table, column: columnOf(other.table, name)! }, { ref: j.ref, table: j.ref.table, column: mine });
      }
    }
  }
  if (lv.where) scan(lv.where[0], lv.where[1]);
  const unique = (r: Ref, cols: Set<string>) => {
    if (!r.table) return true; // a derived table or CTE: cannot tell, assume it is fine
    const all = new Set([...cols, ...(fixed.get(r) ?? [])]);
    return uniqueSets(r.table, ctx).some((set) => set.every((c) => all.has(c)));
  };
  return { edges: [...edges.values()], unique, pairs };
}

/** The refs on `from`'s side of the graph once `cut` is removed. */
function sideOf(from: Ref, cut: Edge, edges: Edge[]): Set<Ref> {
  const seen = new Set<Ref>([from]);
  const todo = [from];
  while (todo.length) {
    const r = todo.pop()!;
    for (const e of edges) {
      if (e === cut) continue;
      const next = e.a === r ? e.b : e.b === r ? e.a : null;
      if (next && !seen.has(next)) {
        seen.add(next);
        todo.push(next);
      }
    }
  }
  return seen;
}

function joinFanout(toks: Token[], lv: Level, ctx: LintContext, emit: Emit) {
  if (lv.refs.length < 2) return;
  const { edges, unique } = joinGraph(toks, lv, ctx);
  if (!edges.length) return;
  const where = (r: Ref): [number, number] => {
    const j = lv.joins.find((x) => x.ref === r);
    return j ? [j.joinAt, r.at] : [r.at, r.at];
  };
  const name = (r: Ref) => (r.table ? display(r.table) : r.alias);
  const grouped = !!lv.groupBy || hasAnyAggregate(toks, lv);
  // `LEFT JOIN x … WHERE x.col IS NULL`: only the rows without a match, nothing repeats.
  const antiJoined = (r: Ref) =>
    !!lv.where &&
    toks.slice(lv.where[0], lv.where[1]).some((t, i, w) => {
      const k = lv.where![0] + i;
      if (!owned(lv, k) || !isKw(t, "IS") || !isKw(w[i + 1], "NULL")) return false;
      const c = colEndingAt(toks, k - 1);
      return !!c && resolve(c, lv)?.ref === r;
    });
  const edgesNow = edges.filter((e) => !antiJoined(e.a) && !antiJoined(e.b));
  if (!grouped) {
    // Detail rows: a later table matched by a non-unique column gives several rows per row.
    // When its columns are selected, the detail is what is wanted.
    const selects = (r: Ref) =>
      !!lv.select &&
      toks.slice(lv.select[0], lv.select[1]).some((t, i) => {
        const k = lv.select![0] + i;
        if (!owned(lv, k)) return false;
        if (t.kind === "op" && t.text === "*" && !isP(toks[k - 1], ".")) return true;
        const c = colStartingAt(toks, k);
        return !!c && (c.qualifier === r.alias || (!c.qualifier && resolve(c, lv)?.ref === r));
      });
    for (const e of edgesNow) {
      if (unique(e.b, e.colsB) || selects(e.b)) continue;
      const cols = [...e.colsB].join(tr("common.listSep"));
      emit(
        "join_fanout",
        "info",
        tr("lint.joinMayMatchSeveralRows", { b: name(e.b) }),
        ...where(e.b),
        tr("lint.isntUniqueOneRowLeft", { b: name(e.b), cols }),
      );
    }
    return;
  }
  // Which tables have their rows repeated, and because of which table (the "many" side).
  const repeated = new Map<Ref, { many: Ref; cols: Set<string> }>();
  for (const e of edgesNow) {
    if (!unique(e.b, e.colsB)) for (const r of sideOf(e.a, e, edgesNow)) if (!repeated.has(r)) repeated.set(r, { many: e.b, cols: e.colsB });
    if (!unique(e.a, e.colsA)) for (const r of sideOf(e.b, e, edgesNow)) if (!repeated.has(r)) repeated.set(r, { many: e.a, cols: e.colsA });
  }
  if (!repeated.size) return;
  // GROUP BY a key of one of the repeated tables: each group is one parent row with its children,
  // so COUNT(*) counts the children, which is what it is for.
  const groupedCols = new Map<Ref, Set<string>>();
  if (lv.groupBy) {
    for (const [a, b] of splitTop(toks, lv.groupBy[0], lv.groupBy[1])) {
      const c = b - 1 >= a ? colEndingAt(toks, b - 1) : null;
      if (!c || c.a !== a) continue;
      const r = resolve(c, lv);
      if (!r) continue;
      if (!groupedCols.has(r.ref)) groupedCols.set(r.ref, new Set());
      groupedCols.get(r.ref)!.add(lc(r.column.name));
    }
  }
  const perParent = [...repeated.keys()].some((r) => groupedCols.has(r) && unique(r, groupedCols.get(r)!));
  let hit: { r: Ref; why: string } | null = null;
  for (const read of aggregateReads(toks, lv)) {
    if (read.star) {
      if (!perParent) hit ??= { r: [...repeated.keys()][0], why: tr("lint.countsRowsAfterJOIN", { fn: read.fn }) };
      continue;
    }
    for (const alias of read.aliases) {
      const r = lv.refs.find((x) => x.alias === alias);
      if (r && repeated.has(r)) hit ??= { r, why: tr("lint.columnsUsedCountedMoreThan", { fn: read.fn, r: name(r) }) };
    }
  }
  if (!hit) return;
  const { many, cols } = repeated.get(hit.r)!;
  emit(
    "join_fanout",
    "warn",
    tr("lint.joinRepeatsRows", { many: name(many), r: name(hit.r), why: hit.why }),
    ...where(many),
    tr("lint.isntUniqueNotPrimaryKey", { many: name(many), list: [...cols].join(tr("common.listSep")), r: name(hit.r) }),
  );
}

function eqNull(toks: Token[], emit: Emit) {
  /** Open CASEs: true for a simple CASE (`CASE x WHEN …`). */
  const cases: boolean[] = [];
  let assign = false;
  let depthAssign = -1;
  let depth = 0;
  for (let k = 0; k < toks.length; k++) {
    const t = toks[k];
    if (isP(t, "(")) depth++;
    else if (isP(t, ")")) {
      depth--;
      if (assign && depth < depthAssign) assign = false;
    }
    if (t.kind === "word") {
      if (t.up === "SET" || (t.up === "UPDATE" && isKw(toks[k - 1], "KEY"))) {
        assign = true;
        depthAssign = depth;
      } else if (assign && depth === depthAssign && (t.up === "WHERE" || t.up === "FROM" || t.up === "RETURNING")) {
        assign = false;
      }
    }
    if (isKw(t, "CASE")) cases.push(!isKw(toks[k + 1], "WHEN"));
    else if (isKw(t, "END") && cases.length) cases.pop();
    else if (isKw(t, "WHEN") && isKw(toks[k + 1], "NULL") && cases[cases.length - 1]) {
      emit("eq_null", "warn", tr("lint.caseWHENNULLNeverTrue"), k, k + 1, tr("lint.simpleCASEComparesComparingNULL"));
    }
    if (t.kind !== "op" || !(t.text === "=" || t.text === "<>" || t.text === "!=")) continue;
    // `SET col = NULL`: an assignment, not a comparison.
    if (assign && depth === depthAssign && t.text === "=") {
      const c = colEndingAt(toks, k - 1);
      const before = c ? toks[c.a - 1] : undefined;
      if (c && (isKw(before, "SET") || isKw(before, "UPDATE") || isP(before, ","))) continue;
    }
    const nullAfter = isKw(toks[k + 1], "NULL");
    const nullBefore = isKw(toks[k - 1], "NULL") && !isKw(toks[k - 2], "IS") && !isKw(toks[k - 2], "NOT");
    if (!nullAfter && !nullBefore) continue;
    const a = nullBefore ? k - 1 : k;
    const b = nullAfter ? k + 1 : k;
    const neg = t.text !== "=";
    emit(
      "eq_null",
      "warn",
      tr("lint.nullNeverTrue", { text: t.text }),
      a,
      b,
      tr("lint.comparingNULLGivesNULLNot", { effect: neg ? tr("lint.neverSelectsRow") : tr("lint.neverSelectsRow"), not: neg ? "NOT " : "" }),
    );
  }
}

/** The one column a subquery selects, resolved; through a CTE when it selects from one. */
function selectedColumn(toks: Token[], sub: Level, levels: Level[], depth = 0): { r: Resolved; lv: Level } | null {
  if (!sub.select || depth > 4) return null;
  const items = splitTop(toks, sub.select[0], sub.select[1]);
  if (items.length !== 1) return null;
  let [a, b] = items[0];
  if (isKw(toks[a], "DISTINCT")) a++;
  if (isKw(toks[b - 2], "AS") && isName(toks[b - 1])) b -= 2;
  const c = colStartingAt(toks, a);
  if (!c || c.b !== b - 1) return null;
  const r = resolve(c, sub);
  if (r) return { r, lv: sub };
  // `… FROM cte`: follow the CTE's column of that name.
  const ref = c.qualifier ? sub.refs.find((x) => x.alias === c.qualifier) : sub.refs.length === 1 ? sub.refs[0] : null;
  if (!ref || ref.table || !ref.name) return null;
  const body = levels.find((l) => l.cte === ref.name);
  if (!body?.select) return null;
  const out = splitTop(toks, body.select[0], body.select[1]);
  if (out.length !== 1) return null; // only the simple case: the CTE selects that one column
  const inner = selectedColumn(toks, body, levels, depth + 1);
  return inner && lc(inner.r.column.name) === lc(c.name) ? inner : null;
}

function notInNull(toks: Token[], levels: Level[], emit: Emit) {
  for (let k = 0; k < toks.length; k++) {
    // `x NOT IN (SELECT …)`, `NOT (x IN (SELECT …))`, `x <> ALL (SELECT …)`
    let at = -1;
    if (isKw(toks[k], "IN") && isP(toks[k + 1], "(") && startsQuery(toks[k + 2])) {
      if (isKw(toks[k - 1], "NOT")) at = k - 1;
      else {
        const c = colEndingAt(toks, k - 1);
        if (c && isP(toks[c.a - 1], "(") && isKw(toks[c.a - 2], "NOT")) at = c.a - 2;
      }
    } else if (
      toks[k].kind === "op" &&
      (toks[k].text === "<>" || toks[k].text === "!=") &&
      isKw(toks[k + 1], "ALL") &&
      isP(toks[k + 2], "(") &&
      startsQuery(toks[k + 3])
    ) {
      at = k;
      k++;
    }
    if (at < 0) continue;
    const sub = levels.find((l) => l.s === k + 2);
    if (!sub) continue;
    const found = selectedColumn(toks, sub, levels);
    if (!found) continue;
    const { r } = found;
    if (!r.column.nullable || r.column.pk) continue;
    // `WHERE x IS NOT NULL` in the subquery (or the CTE it reads) takes care of it.
    for (const lv of new Set([sub, found.lv])) {
      if (!lv.where) continue;
      let guarded = false;
      for (let w = lv.where[0]; w < lv.where[1]; w++) {
        if (isKw(toks[w], "IS") && isKw(toks[w + 1], "NOT") && isKw(toks[w + 2], "NULL")) {
          const before = colEndingAt(toks, w - 1);
          if (before && lc(before.name) === lc(r.column.name)) guarded = true;
        }
      }
      if (guarded) at = -1;
    }
    if (at < 0) continue;
    // An inner join on it, or a WHERE comparing it, also excludes NULLs — but only an explicit
    // IS NOT NULL is certain; stay with the warning.
    emit(
      "not_in_null",
      "warn",
      tr("lint.notSubqueryNULL", { name: r.column.name }),
      at,
      at + 1,
      tr("lint.allowsNULLIfSubqueryReturns", { table: display(r.table), name: r.column.name }),
    );
  }
}

function groupBy(toks: Token[], lv: Level, ctx: LintContext, emit: Emit) {
  if (ctx.dialect !== "mysql" || ctx.sqlMode === null || /ONLY_FULL_GROUP_BY/i.test(ctx.sqlMode)) return;
  if (!lv.groupBy || !lv.select) return;
  const grouped = splitTop(toks, lv.groupBy[0], lv.groupBy[1])
    .map(([a, b]) => {
      const c = colStartingAt(toks, a);
      return c && c.b === b - 1 ? c : null;
    })
    .filter((c): c is ColRef => !!c);
  // Positions (`GROUP BY 1`) and expressions: cannot tell.
  if (grouped.length !== splitTop(toks, lv.groupBy[0], lv.groupBy[1]).length) return;
  const groupedResolved: (Resolved | null)[] = grouped.map((c) => resolve(c, lv));
  // `GROUP BY o.customer_id` with `ON c.id = o.customer_id`: c.id is grouped too.
  const same = (x: Resolved, y: Resolved) => x.ref === y.ref && lc(x.column.name) === lc(y.column.name);
  const { pairs } = joinGraph(toks, lv, ctx);
  for (let grew = true; grew; ) {
    grew = false;
    for (const [x, y] of pairs) {
      for (const [p, q] of [[x, y], [y, x]]) {
        if (groupedResolved.some((g) => g && same(g, p)) && !groupedResolved.some((g) => g && same(g, q))) {
          groupedResolved.push(q);
          grew = true;
        }
      }
    }
  }
  for (const [a0, b0] of splitTop(toks, lv.select[0], lv.select[1])) {
    let a = a0;
    let b = b0;
    if (isKw(toks[a], "DISTINCT")) a++;
    if (isKw(toks[b - 2], "AS") && isName(toks[b - 1])) b -= 2;
    else if (b - a === 2 && isName(toks[b - 1]) && isName(toks[a])) b -= 1; // `x alias`
    const c = colStartingAt(toks, a);
    if (!c || c.b !== b - 1) continue;
    const r = resolve(c, lv);
    if (r) {
      if (groupedResolved.some((g) => g && g.ref === r.ref && lc(g.column.name) === lc(r.column.name))) continue;
      // Grouped by the table's primary key: its other columns are determined.
      const pk = r.table.primaryKey.map(lc);
      if (pk.length && pk.every((p) => groupedResolved.some((g) => g && g.ref === r.ref && lc(g.column.name) === p))) continue;
    } else {
      // Not resolved (a derived table, an alias): cannot tell.
      continue;
    }
    emit(
      "group_by",
      "warn",
      tr("lint.isntGROUPIsntAggregated", { qualifier: c.qualifier ? `${c.qualifier}.` : "", name: c.name }),
      c.a,
      c.b,
      tr("lint.databaseDoesntHaveONLYFULL"),
    );
  }
}

function dateRules(toks: Token[], lv: { refs: Ref[] }, ownedAt: (k: number) => boolean, ctx: LintContext, emit: Emit) {
  for (let k = 0; k < toks.length; k++) {
    if (!ownedAt(k)) continue;
    const t = toks[k];
    // BETWEEN '…' AND '…'
    if (isKw(t, "BETWEEN")) {
      const c = colEndingAt(toks, k - 1);
      if (!c) continue;
      const r = resolve(c, lv);
      if (!r) continue;
      const lo = literalAt(toks, k + 1);
      if (!lo || !isKw(toks[lo.next], "AND")) continue;
      const hi = literalAt(toks, lo.next + 1);
      if (!hi) continue;
      const type = r.column.dataType;
      const dateOnly = DATE_ONLY.test(hi.value.trim()) || (ctx.dialect === "mysql" && /^\d{8}$/.test(hi.value.trim()));
      if (isTimestampType(type) && dateOnly && (hi.typed === null || hi.typed === "DATE")) {
        emit(
          "between_date",
          "warn",
          tr("lint.betweensUpperBoundJustDate", { value: hi.value }),
          k,
          hi.next - 1,
          tr("lint.equals000000So", { name: r.column.name, type, value: hi.value, value2: lo.value }),
        );
      }
      if (ctx.dialect === "postgres" && isTzType(type)) {
        const lit = [lo, hi].find((l) => DATE_TIME_NO_ZONE.test(l.value.trim()) && l.typed !== "TIMESTAMPTZ");
        if (lit) tzEmit(r, lit.value, k - 1 - (c.b - c.a), hi.next - 1, emit);
      }
      continue;
    }
    // col <op> '…' (either side)
    if (ctx.dialect === "postgres" && t.kind === "op" && ["=", "<", ">", "<=", ">=", "<>", "!="].includes(t.text)) {
      const pairs: [ColRef | null, ReturnType<typeof literalAt>, number, number][] = [];
      const left = colEndingAt(toks, k - 1);
      const rightLit = literalAt(toks, k + 1);
      if (left && rightLit) pairs.push([left, rightLit, left.a, rightLit.next - 1]);
      const right = colStartingAt(toks, k + 1);
      const leftLit = stringValue(toks[k - 1]);
      if (right && leftLit !== null) pairs.push([right, { value: leftLit, next: k, typed: null }, k - 1, right.b]);
      // `date(col) = '…'` / `col::date = '…'`: the day is cut in the session's time zone.
      const day = dayOf(toks, k - 1);
      if (day && rightLit && !left) {
        const r = resolve(day.c, lv);
        if (r && isTzType(r.column.dataType)) {
          emit(
            "tz_literal",
            "info",
            tr("lint.dateTakenSessionTimeZone", { name: r.column.name }),
            day.a,
            rightLit.next - 1,
            tr("lint.hasTimeZoneConvertingDate", { name: r.column.name, dataType: r.column.dataType }),
          );
        }
      }
      for (const [c, lit, a, b] of pairs) {
        if (!c || !lit) continue;
        const r = resolve(c, lv);
        if (!r || !isTzType(r.column.dataType)) continue;
        if (lit.typed === "TIMESTAMPTZ" || !DATE_TIME_NO_ZONE.test(lit.value.trim())) continue;
        tzEmit(r, lit.value, a, b, emit);
      }
    }
  }
}

/** `date(col)` or `col::date` ending at token `b`. */
function dayOf(toks: Token[], b: number): { c: ColRef; a: number } | null {
  if (isKw(toks[b], "DATE") && toks[b - 1]?.kind === "op" && toks[b - 1].text === "::") {
    const c = colEndingAt(toks, b - 2);
    return c ? { c, a: c.a } : null;
  }
  if (isP(toks[b], ")")) {
    const c = colEndingAt(toks, b - 1);
    if (c && isP(toks[c.a - 1], "(") && isKw(toks[c.a - 2], "DATE")) return { c, a: c.a - 2 };
  }
  return null;
}

function tzEmit(r: Resolved, value: string, a: number, b: number, emit: Emit) {
  emit(
    "tz_literal",
    "info",
    tr("lint.hasNoTimeZoneRead", { value }),
    a,
    b,
    tr("lint.hasTimeZoneButDoesnt", { name: r.column.name, dataType: r.column.dataType, value }),
  );
}

/** A big table this level reads whole (no WHERE, LIMIT or GROUP BY), looking into derived tables and CTEs. */
function readsWhole(toks: Token[], lv: Level, levels: Level[], ctx: LintContext, depth = 0): Ref | null {
  if (depth > 4 || lv.where || lv.hasLimit || !lv.from || lv.groupBy || onlyAggregates(toks, lv)) return null;
  for (const r of lv.refs) {
    if (r.table) {
      if (r.table.rows !== null && r.table.rows >= ctx.bigTableRows) return r;
      continue;
    }
    const inner = r.name ? levels.find((l) => l.cte === r.name) : levels.find((l) => l.s === r.at + 1 && !l.cte);
    const hit = inner ? readsWhole(toks, inner, levels, ctx, depth + 1) : null;
    if (hit) return hit;
  }
  return null;
}

function bigTable(toks: Token[], lv: Level, levels: Level[], ctx: LintContext, emit: Emit) {
  if (!lv.top) return;
  const r = readsWhole(toks, lv, levels, ctx);
  if (r?.table?.rows != null) {
    emit(
      "big_table",
      "info",
      tr("lint.hasAboutRowsNoWHERE", { table: display(r.table), rows: r.table.rows.toLocaleString("en-US") }),
      r.at,
      r.at,
      tr("lint.readsWholeTableOnlyFirst"),
    );
  }
}

/** Findings of one statement; positions are offset by `from`. */
export function lintStatement(sql: string, from: number, ctx: LintContext): Finding[] {
  const toks = tokenizeSql(sql, ctx.dialect);
  const out: Finding[] = [];
  const seen = new Set<string>();
  const emit: Emit = (rule, level, message, a, b, detail) => {
    const ta = toks[Math.max(0, Math.min(a, toks.length - 1))];
    const tb = toks[Math.max(0, Math.min(b, toks.length - 1))];
    if (!ta || !tb) return;
    const f = { rule, level, message, detail, from: from + ta.from, to: from + Math.max(ta.to, tb.to) };
    const key = `${rule}:${f.from}:${f.to}`;
    if (seen.has(key)) return;
    seen.add(key);
    out.push(f);
  };
  let first = 0;
  while (isP(toks[first], "(")) first++;
  const head = toks[first];
  if (!head) return out;

  // UPDATE / DELETE without WHERE (the same check as the run confirmation).
  const danger = dangerOf(sql, ctx.dialect);
  if (danger && (danger.kind === "update" || danger.kind === "delete")) {
    emit("no_where", "danger", tr("lint.verbReason", { verb: danger.kind === "update" ? "UPDATE" : "DELETE", reason: danger.reason }), first, first, tr("lint.changesEveryRowWholeTable"));
  }

  eqNull(toks, emit);

  const levels: Level[] = [];
  if (startsQuery(head)) {
    readLevels(toks, first, toks.length, ctx, true, levels);
  } else {
    // Subqueries of other statements (INSERT … SELECT, UPDATE … WHERE x IN (SELECT …)).
    for (let k = 0; k < toks.length; k++) {
      if (startsQuery(toks[k]) && (isP(toks[k - 1], "(") || k > first)) {
        const close = isP(toks[k - 1], "(") ? closingParen(toks, k - 1) : toks.length;
        readLevels(toks, k, close, ctx, false, levels);
        k = close;
      }
    }
    // UPDATE t / DELETE FROM t: the target's columns in its WHERE.
    if (isKw(head, "UPDATE") || isKw(head, "DELETE")) {
      let i = first + 1;
      if (isKw(toks[i], "FROM")) i++;
      while (toks[i] && toks[i].kind === "word" && ["LOW_PRIORITY", "QUICK", "IGNORE", "ONLY"].includes(toks[i].up)) i++;
      const r = readRef(toks, i, toks.length, ctx);
      if (r) {
        const scope = { refs: [r.ref] };
        const nested = levels.map((l) => [l.s, l.e] as [number, number]);
        dateRules(toks, scope, (k) => !nested.some(([a, b]) => k >= a && k < b), ctx, emit);
      }
    }
  }
  for (const lv of levels) {
    joinFanout(toks, lv, ctx, emit);
    groupBy(toks, lv, ctx, emit);
    dateRules(toks, lv, (k) => owned(lv, k), ctx, emit);
    bigTable(toks, lv, levels, ctx, emit);
  }
  notInNull(toks, levels, emit);
  const rank: Record<LintLevel, number> = { danger: 0, warn: 1, info: 2 };
  return out.sort((x, y) => rank[x.level] - rank[y.level] || x.from - y.from);
}

/** Findings of several statements (as split by the editor). */
export function lintStatements(statements: { sql: string; from: number }[], ctx: LintContext): Finding[] {
  return statements.flatMap((s) => lintStatement(s.sql, s.from, ctx));
}

/** The names a statement mentions (words and quoted names, lower case): enough to ask only for those tables' structure. */
export function sqlNames(sql: string, dialect: Dialect): string[] {
  const out = new Set<string>();
  for (const t of tokenizeSql(sql, dialect)) if (t.kind === "word" || t.kind === "ident") out.add(t.text.toLowerCase());
  return [...out].slice(0, 2000);
}
