/**
 * Statements that touch a whole table or drop an object, found before they run so the user
 * is asked once (production connections, or every connection when the setting is on):
 *
 * - UPDATE / DELETE without an outer WHERE (MySQL multi-table `UPDATE a JOIN b … SET`,
 *   `DELETE a, b FROM …`, `DELETE FROM a USING …`, PostgreSQL `UPDATE … FROM`, `DELETE … USING`),
 *   or with a WHERE that is always true (`1=1`, `true`, `1`, `'a'='a'`, `id = id`, `x LIKE '%'`,
 *   `… OR 1=1`);
 * - TRUNCATE, DROP TABLE / DATABASE / SCHEMA, MariaDB's CREATE OR REPLACE TABLE / DATABASE /
 *   SCHEMA (it drops what was there);
 * - the same inside the CTEs of a statement (PostgreSQL data-modifying CTEs), and the
 *   statement of `EXPLAIN ANALYZE`, MariaDB's `ANALYZE …` and `SET STATEMENT … FOR …` (they run it).
 *
 * Uses the shared tokenizer, so WHERE in strings and comments does not count, and only a
 * WHERE at the statement's own parenthesis depth does: `UPDATE t SET a = (SELECT … WHERE …)`
 * has none. A LIMIT without WHERE (MySQL / SQLite) touches some rows, not the table: not flagged.
 */
import type { Dialect } from "./sql";
import { closingParen, isKw, type Token, tokenizeSql } from "./sqlTokens";
import { tr } from "@/i18n";

export interface DangerTarget {
  type: "table" | "database" | "schema";
  schema: string | null;
  name: string;
}

export type DangerWhy = "noWhere" | "alwaysTrue" | "truncate" | "dropTable" | "dropDatabase" | "dropSchema";

export interface Danger {
  kind: "update" | "delete" | "truncate" | "drop";
  /** Why, as a code (what is stored, e.g. by scheduled tasks). */
  why: DangerWhy;
  /** `alwaysTrue`: the condition, shortened. */
  condition?: string;
  /** Why, for the confirmation: 没有 WHERE 条件 / WHERE 条件恒为真（1=1）/ 清空表 / 删除表. */
  reason: string;
  targets: DangerTarget[];
}

/** `why` in the current language. */
export function dangerReason(why: DangerWhy, condition?: string): string {
  switch (why) {
    case "noWhere":
      return tr("run.noWHEREConditionSoWhole");
    case "alwaysTrue":
      return tr("run.whereConditionAlwaysTrueSo", { condition: condition ?? "" });
    case "truncate":
      return tr("run.deletesAllDataTable");
    case "dropTable":
      return tr("run.dropsTableAllData");
    case "dropDatabase":
      return tr("run.dropsWholeDatabase");
    case "dropSchema":
      return tr("run.dropsWholeSchemaAllObjects");
  }
}

/**
 * Nesting deeper than this (CTE bodies, `NOT NOT …`, `a OR (b AND (…))`) isn't read further: no
 * one writes it, and reading it would run out of stack. What lies that deep isn't called
 * dangerous here; the backup before the change still covers it (it asks about statements nested
 * that deep, and backs up the rows a condition that deep matches).
 */
const MAX_NESTING = 32;

/** What is dangerous about `sql` (one statement), or `null`. */
export function dangerOf(sql: string, dialect: Dialect): Danger | null {
  return check(tokenizeSql(sql, dialect), sql, dialect);
}

/** Past `SET STATEMENT var = value, … FOR` (MariaDB): the index of the statement it runs. */
function setStatementBody(toks: Token[], i: number): number | null {
  if (!isKw(toks[i], "SET") || !isKw(toks[i + 1], "STATEMENT")) return null;
  for (let k = i + 2; k < toks.length; k++) {
    if (toks[k].text === "(") k = closingParen(toks, k);
    else if (isKw(toks[k], "FOR")) return k + 1;
  }
  return null;
}

/** Past MariaDB's `ANALYZE [FORMAT=JSON]` before a statement, which it runs (not ANALYZE TABLE). */
function analyzeBody(toks: Token[], i: number): number | null {
  if (!isKw(toks[i], "ANALYZE")) return null;
  let k = i + 1;
  if (isKw(toks[k], "FORMAT") && toks[k + 1]?.text === "=") k += 3;
  const next = toks[k];
  if (!next || next.kind !== "word" || ["TABLE", "TABLES", "NO_WRITE_TO_BINLOG", "LOCAL"].includes(next.up)) return null;
  return k;
}

function check(toks: Token[], src: string, dialect: Dialect, depth = 0): Danger | null {
  let i = 0;
  while (toks[i]?.text === "(") i++; // `(DELETE …)` is not valid anyway; be lenient
  // MariaDB runs the statement after `SET STATEMENT … FOR` (which may nest) and after `ANALYZE`.
  for (;;) {
    const body = dialect === "mysql" ? (setStatementBody(toks, i) ?? analyzeBody(toks, i)) : null;
    if (body === null) break;
    i = body;
  }
  // EXPLAIN runs the statement only with ANALYZE (PostgreSQL / MySQL).
  if (isKw(toks[i], "EXPLAIN") || isKw(toks[i], "DESCRIBE") || isKw(toks[i], "DESC")) {
    i++;
    let analyze = false;
    if (toks[i]?.text === "(") {
      const close = closingParen(toks, i);
      analyze = toks.slice(i, close).some((t) => isKw(t, "ANALYZE") || isKw(t, "ANALYSE"));
      i = close + 1;
    }
    while (toks[i]?.kind === "word" && ["ANALYZE", "ANALYSE", "VERBOSE", "FORMAT", "EXTENDED", "QUERY", "PLAN"].includes(toks[i].up)) {
      if (toks[i].up === "ANALYZE" || toks[i].up === "ANALYSE") analyze = true;
      i++;
      if (toks[i - 1].up === "FORMAT" && toks[i]?.text === "=") i += 2;
    }
    if (!analyze) return null;
  }
  // WITH: each CTE body may itself modify data (PostgreSQL); then the main statement.
  if (isKw(toks[i], "WITH")) {
    i++;
    if (isKw(toks[i], "RECURSIVE")) i++;
    while (i < toks.length) {
      // name [(cols)] AS [NOT] [MATERIALIZED] ( body )
      i++;
      if (toks[i]?.text === "(") i = closingParen(toks, i) + 1;
      if (!isKw(toks[i], "AS")) return null;
      i++;
      while (isKw(toks[i], "NOT") || isKw(toks[i], "MATERIALIZED")) i++;
      if (toks[i]?.text !== "(") return null;
      const close = closingParen(toks, i);
      const inner = depth < MAX_NESTING ? check(toks.slice(i + 1, close), src, dialect, depth + 1) : null;
      if (inner) return inner;
      i = close + 1;
      if (toks[i]?.text === ",") i++;
      else break;
    }
  }
  const head = toks[i];
  if (!head || head.kind !== "word") return null;
  const rest = toks.slice(i);
  switch (head.up) {
    case "UPDATE":
      return updateOrDelete(rest, src, dialect, "update");
    case "DELETE":
      return updateOrDelete(rest, src, dialect, "delete");
    case "TRUNCATE":
      return truncate(rest);
    case "DROP":
      return drop(rest);
    case "CREATE":
      // MariaDB `CREATE OR REPLACE TABLE / DATABASE / SCHEMA` drops what was there first
      // (`REPLACE` stands where drop() expects `DROP`); TEMPORARY tables, views and the rest don't count.
      return dialect === "mysql" && isKw(rest[1], "OR") && isKw(rest[2], "REPLACE") ? drop(rest.slice(2)) : null;
    default:
      return null;
  }
}

const name = (t: Token | undefined): t is Token => !!t && (t.kind === "ident" || t.kind === "word");

/** `[db.]name` at `i`; returns it and the index after it. */
function objectName(toks: Token[], i: number): { schema: string | null; name: string; next: number } | null {
  if (!name(toks[i])) return null;
  let schema: string | null = null;
  let n = toks[i].text;
  let j = i + 1;
  while (toks[j]?.text === "." && name(toks[j + 1])) {
    schema = n;
    n = toks[j + 1].text;
    j += 2;
  }
  return { schema, name: n, next: j };
}

const STOP = new Set(["WHERE", "SET", "USING", "FROM", "ORDER", "LIMIT", "RETURNING", "ON", "WINDOW", "OUTPUT"]);
const JOINS = new Set(["JOIN", "INNER", "LEFT", "RIGHT", "FULL", "OUTER", "CROSS", "NATURAL", "STRAIGHT_JOIN"]);

/**
 * Table references from `i` up to a keyword in `stop` at depth 0: names (with an alias),
 * comma lists, JOIN … ON …; subqueries are skipped.
 */
function tableList(toks: Token[], i: number, stop: Set<string>): { tables: DangerTarget[]; aliases: (string | null)[]; next: number } {
  const tables: DangerTarget[] = [];
  const aliases: (string | null)[] = [];
  let expectTable = true;
  while (i < toks.length) {
    const t = toks[i];
    if (t.text === "(") {
      i = closingParen(toks, i) + 1;
      expectTable = false;
      continue;
    }
    if (t.text === ";") break;
    if (t.kind === "word" && stop.has(t.up)) break;
    if (t.text === ",") {
      expectTable = true;
      i++;
      continue;
    }
    if (t.kind === "word" && JOINS.has(t.up)) {
      if (t.up === "JOIN" || t.up === "STRAIGHT_JOIN") expectTable = true;
      i++;
      continue;
    }
    if (t.kind === "word" && t.up === "ON") break;
    if (expectTable && (t.kind === "word" && (t.up === "ONLY" || t.up === "LATERAL"))) {
      i++;
      continue;
    }
    if (expectTable) {
      const o = objectName(toks, i);
      if (o) {
        tables.push({ type: "table", schema: o.schema, name: o.name });
        i = o.next;
        if (toks[i]?.text === "*") i++; // PostgreSQL `t *` (descendants)
        let alias: string | null = null;
        if (isKw(toks[i], "AS") && name(toks[i + 1])) {
          alias = toks[i + 1].text;
          i += 2;
        } else if (toks[i]?.kind === "ident" || (toks[i]?.kind === "word" && !stop.has(toks[i].up) && !JOINS.has(toks[i].up) && !NOT_ALIAS.has(toks[i].up))) {
          alias = toks[i].text;
          i++;
        }
        aliases.push(alias);
        expectTable = false;
        continue;
      }
    }
    i++;
  }
  return { tables, aliases, next: i };
}

const NOT_ALIAS = new Set(["ON", "USING", "WHERE", "SET", "FROM", "ORDER", "LIMIT", "RETURNING", "PARTITION", "FORCE", "USE", "IGNORE"]);

/** Index of the next token that is one of `kws` at depth 0 (from `i`), or -1. */
function findTop(toks: Token[], i: number, kws: string[]): number {
  let depth = 0;
  for (let k = i; k < toks.length; k++) {
    const t = toks[k];
    if (t.kind === "punct") {
      if (t.text === "(" || t.text === "[") depth++;
      else if (t.text === ")" || t.text === "]") depth = Math.max(0, depth - 1);
      else if (t.text === ";" && depth === 0) return -1;
    } else if (depth === 0 && t.kind === "word" && kws.includes(t.up)) return k;
  }
  return -1;
}

function updateOrDelete(toks: Token[], src: string, dialect: Dialect, kind: "update" | "delete"): Danger | null {
  let i = 1;
  const MODS = ["LOW_PRIORITY", "IGNORE", "QUICK", "ONLY"];
  while (toks[i]?.kind === "word" && MODS.includes(toks[i].up)) i++;
  // SQLite `UPDATE OR REPLACE t`.
  if (kind === "update" && isKw(toks[i], "OR")) i += 2;
  let targets: DangerTarget[];
  if (kind === "update") {
    targets = tableList(toks, i, new Set(["SET"])).tables;
  } else if (isKw(toks[i], "FROM")) {
    // DELETE FROM a [, b] [USING …] — the tables after FROM (before USING) are deleted from.
    targets = tableList(toks, i + 1, new Set(["WHERE", "USING", "ORDER", "LIMIT", "RETURNING"])).tables;
  } else {
    // MySQL: DELETE a, b FROM … — the names before FROM (`a.*` allowed), often aliases.
    const l = tableList(toks, i, new Set(["FROM", "USING"]));
    const from = isKw(toks[l.next], "FROM") || isKw(toks[l.next], "USING") ? tableList(toks, l.next + 1, STOP) : null;
    targets = l.tables.map((t) => {
      const k = from ? from.aliases.findIndex((a) => a !== null && a.toLowerCase() === t.name.toLowerCase()) : -1;
      return k >= 0 && from ? from.tables[k] : t;
    });
  }
  const where = findTop(toks, 1, ["WHERE"]);
  if (where < 0) {
    if (findTop(toks, 1, ["LIMIT"]) >= 0) return null;
    return { kind, why: "noWhere", reason: dangerReason("noWhere"), targets: targets.length ? targets : [{ type: "table", schema: null, name: "?" }] };
  }
  const end = findTop(toks, where + 1, ["ORDER", "LIMIT", "RETURNING", "GROUP", "HAVING", "WINDOW"]);
  const cond = toks.slice(where + 1, end < 0 ? undefined : end).filter((t) => t.text !== ";");
  if (cond.length > 0 && cond[0].up === "CURRENT" && cond[1]?.up === "OF") return null;
  if (cond.length > 0 && always(cond, dialect)) {
    // From the tokens, not the source slice: a comment between them isn't shown, so
    // `id = 1 -- c\nOR 1=1` reads `id = 1 OR 1=1`. A gap of any kind is one space.
    const text = cond.map((t, k) => (k > 0 && t.from > cond[k - 1].to ? " " : "") + src.slice(t.from, t.to).replace(/\s+/g, " ")).join("");
    const condition = text.length > 40 ? `${text.slice(0, 40)}…` : text;
    return { kind, why: "alwaysTrue", condition, reason: dangerReason("alwaysTrue", condition), targets };
  }
  return null;
}

function truncate(toks: Token[]): Danger | null {
  let i = 1;
  if (isKw(toks[i], "TABLE")) i++;
  const { tables } = tableList(toks, i, new Set(["RESTART", "CONTINUE", "CASCADE", "RESTRICT"]));
  return { kind: "truncate", why: "truncate", reason: dangerReason("truncate"), targets: tables };
}

function drop(toks: Token[]): Danger | null {
  const what = toks[1];
  if (!what || what.kind !== "word") return null;
  let type: DangerTarget["type"];
  if (what.up === "TABLE") type = "table";
  else if (what.up === "DATABASE") type = "database";
  else if (what.up === "SCHEMA") type = "schema";
  else return null;
  let i = 2;
  if (isKw(toks[i], "IF") && isKw(toks[i + 1], "EXISTS")) i += 2;
  const targets: DangerTarget[] = [];
  while (i < toks.length) {
    const o = objectName(toks, i);
    if (!o) break;
    targets.push(type === "table" ? { type, schema: o.schema, name: o.name } : { type, schema: null, name: o.name });
    i = o.next;
    if (toks[i]?.text !== ",") break;
    i++;
  }
  const why: DangerWhy = type === "table" ? "dropTable" : type === "database" ? "dropDatabase" : "dropSchema";
  return { kind: "drop", why, reason: dangerReason(why), targets };
}

// ---- Conditions that are always true ---------------------------------------------------------

/** Splits at depth-0 tokens matching `sep`. */
function splitTop(toks: Token[], sep: (t: Token) => boolean): Token[][] {
  const parts: Token[][] = [[]];
  let depth = 0;
  for (const t of toks) {
    if (t.kind === "punct" && (t.text === "(" || t.text === "[")) depth++;
    else if (t.kind === "punct" && (t.text === ")" || t.text === "]")) depth--;
    if (depth === 0 && sep(t)) parts.push([]);
    else parts[parts.length - 1].push(t);
  }
  return parts;
}

/** `( … )` around the whole condition, however many: where each `(` closes is found once. */
function unwrap(toks: Token[]): Token[] {
  const n = toks.length;
  if (n < 2 || toks[0].text !== "(") return toks;
  const close = new Array<number>(n).fill(n);
  const open: number[] = [];
  for (let k = 0; k < n; k++) {
    const t = toks[k];
    if (t.kind !== "punct") continue;
    if (t.text === "(") open.push(k);
    else if (t.text === ")" && open.length > 0) close[open.pop() as number] = k;
  }
  let w = 0;
  while (2 * w + 2 <= n && toks[w].text === "(" && close[w] === n - 1 - w) w++;
  return w > 0 ? toks.slice(w, n - w) : toks;
}

type Lit = { num: number } | { str: string } | { bool: boolean };

function literal(toks: Token[]): Lit | null {
  let sign = 1;
  let k = 0;
  if (toks.length === 2 && toks[0].kind === "op" && (toks[0].text === "-" || toks[0].text === "+")) {
    sign = toks[0].text === "-" ? -1 : 1;
    k = 1;
  }
  if (toks.length !== k + 1) return null;
  const t = toks[k];
  if (t.kind === "number") {
    const v = Number(t.text);
    return Number.isFinite(v) ? { num: sign * v } : null;
  }
  if (k > 0) return null;
  if (t.kind === "word" && (t.up === "TRUE" || t.up === "FALSE")) return { bool: t.up === "TRUE" };
  if (t.kind === "string") {
    const m = /^[Ee]?'([\s\S]*)'$/.exec(t.text) ?? /^"([\s\S]*)"$/.exec(t.text);
    return m ? { str: m[1] } : null;
  }
  return null;
}

const truthy = (l: Lit): boolean | null => ("bool" in l ? l.bool : "num" in l ? l.num !== 0 : null);

const COMPARE = new Set(["=", "==", "<>", "!=", "<", ">", "<=", ">=", "<=>"]);

function compareLits(a: Lit, op: string, b: Lit): boolean | null {
  let x: number | string;
  let y: number | string;
  if ("str" in a && "str" in b) {
    x = a.str;
    y = b.str;
    if (op !== "=" && op !== "==" && op !== "<>" && op !== "!=" && op !== "<=>") return null;
  } else {
    const num = (l: Lit) => ("num" in l ? l.num : "bool" in l ? (l.bool ? 1 : 0) : null);
    const nx = num(a);
    const ny = num(b);
    if (nx === null || ny === null) return null;
    x = nx;
    y = ny;
  }
  switch (op) {
    case "=":
    case "==":
    case "<=>":
      return x === y;
    case "<>":
    case "!=":
      return x !== y;
    case "<":
      return x < y;
    case ">":
      return x > y;
    case "<=":
      return x <= y;
    case ">=":
      return x >= y;
  }
  return null;
}

/** Same column reference on both sides (`id = id`, `t.a = t.a`). */
function sameRef(a: Token[], b: Token[]): boolean {
  if (a.length === 0 || a.length !== b.length) return false;
  if (!a.every((t) => t.kind === "word" || t.kind === "ident" || t.text === ".")) return false;
  if (a.some((t) => t.kind === "word" && /^(NULL|TRUE|FALSE|RANDOM|RAND|NOW)$/.test(t.up))) return false;
  return a.every((t, k) => t.kind === b[k].kind && (t.kind === "ident" ? t.text === b[k].text : t.up === b[k].up));
}

/** Whether the condition holds for every row (as far as tokens tell). */
export function always(toks: Token[], dialect: Dialect, depth = 0): boolean {
  if (depth > MAX_NESTING) return false;
  toks = unwrap(toks);
  if (toks.length === 0) return false;
  const or = splitTop(toks, (t) => (t.kind === "word" && t.up === "OR") || (dialect === "mysql" && t.text === "||"));
  if (or.length > 1) return or.some((p) => always(p, dialect, depth + 1));
  const and = splitTop(toks, (t) => (t.kind === "word" && t.up === "AND") || (dialect === "mysql" && t.text === "&&"));
  if (and.length > 1) return and.every((p) => always(p, dialect, depth + 1));
  // NOT <false>
  if (toks[0].kind === "word" && toks[0].up === "NOT") return never(toks.slice(1), dialect, depth + 1);
  const lit = literal(toks);
  if (lit) return truthy(lit) === true;
  // a <op> b
  for (let k = 1; k < toks.length - 1; k++) {
    const t = toks[k];
    if (t.kind === "op" && COMPARE.has(t.text)) {
      const left = unwrap(toks.slice(0, k));
      const right = unwrap(toks.slice(k + 1));
      const a = literal(left);
      const b = literal(right);
      if (a && b) return compareLits(a, t.text, b) === true;
      if ((t.text === "=" || t.text === "<=>" || t.text === ">=" || t.text === "<=") && sameRef(left, right)) return true;
      return false;
    }
    if (t.kind === "word" && t.up === "LIKE" && k === toks.length - 2) {
      const pat = literal([toks[k + 1]]);
      return !!pat && "str" in pat && /^%+$/.test(pat.str);
    }
  }
  return false;
}

function never(toks: Token[], dialect: Dialect, depth: number): boolean {
  if (depth > MAX_NESTING) return false;
  toks = unwrap(toks);
  const lit = literal(toks);
  if (lit) return truthy(lit) === false;
  for (let k = 1; k < toks.length - 1; k++) {
    const t = toks[k];
    if (t.kind === "op" && COMPARE.has(t.text)) {
      const a = literal(unwrap(toks.slice(0, k)));
      const b = literal(unwrap(toks.slice(k + 1)));
      return !!a && !!b && compareLits(a, t.text, b) === false;
    }
  }
  return toks[0]?.up === "NOT" && always(toks.slice(1), dialect, depth + 1);
}

export interface FoundDanger extends Danger {
  /** Index of the statement among the ones about to run. */
  index: number;
  sql: string;
}

/** The dangerous statements among `statements`, in order. */
export function findDangers(statements: { sql: string }[], dialect: Dialect): FoundDanger[] {
  const out: FoundDanger[] = [];
  statements.forEach((s, index) => {
    const d = dangerOf(s.sql, dialect);
    if (d) out.push({ ...d, index, sql: s.sql });
  });
  return out;
}

/** `db.t` / `t` for the confirmation. */
export function targetText(t: DangerTarget): string {
  return t.schema ? `${t.schema}.${t.name}` : t.name;
}
