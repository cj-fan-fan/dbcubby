/**
 * JOIN completion (SQL editor): after `JOIN` the tables related to the ones already in the
 * statement, with their ON condition; after `JOIN t ON` the condition itself. Relations are
 * the database's foreign keys plus the ER diagram's virtual relations.
 *
 * Pure functions over the text before the cursor; a small tokenizer, not a parser: strings
 * and comments are skipped, subqueries are not looked into.
 */
import { type Token as SqlToken, tokenizeSql } from "./sqlTokens";
import { tr } from "@/i18n";

export interface JoinTable {
  schema: string | null;
  name: string;
}

/** A link between two tables: `from` references `to` (foreign key, or a virtual one). */
export interface JoinRelation {
  from: JoinTable;
  fromColumns: string[];
  to: JoinTable;
  toColumns: string[];
  virtual: boolean;
}

/** A table named in the statement, and what its columns are qualified with there. */
export interface TableInSql {
  schema: string | null;
  name: string;
  alias: string | null;
}

export type QuoteStyle = "ansi" | "mysql";

export interface JoinOption {
  /** What is inserted. */
  apply: string;
  /** Shown in the list. */
  label: string;
  /** Shown next to it: 外键 / 虚拟关系. */
  detail: string;
}

export interface JoinContext {
  /** `table`: right after JOIN; `on`: right after `JOIN <table> [alias] ON`. */
  kind: "table" | "on";
  /** Where the replaced word starts (the partial word typed so far). */
  from: number;
  /** Tables of the statement before the cursor (FROM / JOIN), in order. */
  tables: TableInSql[];
  /** `on`: the table being joined (the last one of `tables`). */
  joined: TableInSql | null;
}

type Token = SqlToken;

const KEYWORDS = new Set(
  (
    "SELECT FROM WHERE JOIN INNER LEFT RIGHT FULL OUTER CROSS NATURAL STRAIGHT_JOIN ON USING AS GROUP ORDER BY " +
    "HAVING LIMIT OFFSET UNION INTERSECT EXCEPT AND OR NOT WINDOW LATERAL SET VALUES INTO UPDATE DELETE INSERT " +
    "RETURNING FOR WITH FETCH QUALIFY USE FORCE IGNORE INDEX PARTITION TABLESAMPLE"
  ).split(" "),
);

/** Identifiers (bare, "…", `…`, […]), dots, commas and parentheses: the shared tokenizer's code tokens. */
function tokenize(src: string): Token[] {
  return tokenizeSql(src).filter(
    (t) => t.kind === "word" || t.kind === "ident" || (t.kind === "punct" && t.text !== "[" && t.text !== "]"),
  );
}

const isIdent = (t: Token | undefined): t is Token =>
  !!t && (t.quoted || (/^[\p{L}_$]/u.test(t.text) && !KEYWORDS.has(t.up)));

/** A table reference at `i`: `[schema.]name [[AS] alias]`; returns it and the next index. */
function tableRefAt(toks: Token[], i: number): { ref: TableInSql; next: number } | null {
  if (!isIdent(toks[i])) return null;
  let schema: string | null = null;
  let name = toks[i].text;
  let j = i + 1;
  if (toks[j]?.text === "." && isIdent(toks[j + 1])) {
    schema = name;
    name = toks[j + 1].text;
    j += 2;
    // database.schema.table (SQL Server style) — keep the last two parts.
    if (toks[j]?.text === "." && isIdent(toks[j + 1])) {
      schema = name;
      name = toks[j + 1].text;
      j += 2;
    }
  }
  let alias: string | null = null;
  if (toks[j]?.up === "AS" && isIdent(toks[j + 1])) {
    alias = toks[j + 1].text;
    j += 2;
  } else if (isIdent(toks[j])) {
    alias = toks[j].text;
    j += 1;
  }
  return { ref: { schema, name, alias }, next: j };
}

/** Tables named after FROM / JOIN (and comma lists after FROM), outside parentheses' depth. */
export function tablesInSql(src: string): TableInSql[] {
  return scan(tokenize(src)).tables;
}

function scan(toks: Token[]): { tables: TableInSql[]; ends: number[] } {
  const tables: TableInSql[] = [];
  const ends: number[] = [];
  let depth = 0;
  // Depth at which the current FROM list is open (comma continues it).
  let fromDepth: number | null = null;
  for (let i = 0; i < toks.length; i++) {
    const t = toks[i];
    if (t.text === "(") depth++;
    else if (t.text === ")") {
      depth = Math.max(0, depth - 1);
      if (fromDepth !== null && depth < fromDepth) fromDepth = null;
    } else if (t.up === "FROM" || t.up === "JOIN" || t.up === "UPDATE" || t.up === "INTO") {
      const r = tableRefAt(toks, i + 1);
      if (t.up === "FROM") fromDepth = depth;
      if (r) {
        tables.push(r.ref);
        ends.push(r.next);
        i = r.next - 1;
      }
    } else if (t.text === "," && fromDepth === depth) {
      const r = tableRefAt(toks, i + 1);
      if (r) {
        tables.push(r.ref);
        ends.push(r.next);
        i = r.next - 1;
      }
    } else if (!t.quoted && (t.up === "WHERE" || t.up === "GROUP" || t.up === "ORDER" || t.up === "JOIN" || t.up === ";")) {
      if (depth === fromDepth) fromDepth = null;
    }
  }
  return { tables, ends };
}

/**
 * Whether the cursor (the end of `before`) is where a JOIN completion applies. `before` is
 * the statement's text up to the cursor.
 */
export function joinContext(before: string): JoinContext | null {
  const toks = tokenize(before);
  if (toks.length === 0) return null;
  // The word being typed (touching the cursor) is replaced; it is not part of the context.
  let last = toks.length - 1;
  let from = before.length;
  const tail = toks[last];
  // Still typing the keyword itself.
  if ((tail.up === "JOIN" || tail.up === "ON") && tail.to === before.length) return null;
  if (tail.to === before.length && (tail.quoted || /^[\p{L}_$]/u.test(tail.text)) && !["JOIN", "ON"].includes(tail.up)) {
    from = tail.from;
    last--;
  }
  const prev = toks[last];
  if (!prev) return null;
  const head = toks.slice(0, last + 1);
  if (prev.up === "JOIN") {
    const { tables } = scan(head);
    return tables.length > 0 ? { kind: "table", from, tables, joined: null } : null;
  }
  if (prev.up === "ON") {
    const { tables } = scan(head.slice(0, -1));
    // `… JOIN t [alias] ON`: the last table must end right before ON.
    for (let k = last - 1; k >= 0; k--) {
      if (head[k].up === "JOIN") {
        const r = tableRefAt(head, k + 1);
        if (!r || r.next !== last) return null;
        const joined = tables[tables.length - 1] ?? null;
        return joined && tables.length > 1 ? { kind: "on", from, tables, joined } : null;
      }
      if (head[k].text === "(" || head[k].text === ")") return null;
    }
  }
  return null;
}

const SIMPLE = /^[a-z_][a-z0-9_$]*$/;

export function quoteIfNeeded(name: string, style: QuoteStyle): string {
  if (SIMPLE.test(name) && !KEYWORDS.has(name.toUpperCase())) return name;
  const q = style === "mysql" ? "`" : '"';
  return q + name.split(q).join(q + q) + q;
}

const same = (a: string, b: string) => a.toLowerCase() === b.toLowerCase();

/** `ref` in the statement is `table` of the catalog (schema compared only when both have one). */
function refIs(ref: TableInSql, table: JoinTable, defaultSchema: string | null): boolean {
  if (!same(ref.name, table.name)) return false;
  const rs = ref.schema ?? defaultSchema;
  return rs === null || table.schema === null || same(rs, table.schema);
}

const qualifier = (r: TableInSql) => r.alias ?? r.name;

function condition(
  a: TableInSql,
  aCols: string[],
  b: TableInSql,
  bCols: string[],
  style: QuoteStyle,
): string {
  const qa = quoteIfNeeded(qualifier(a), style);
  const qb = quoteIfNeeded(qualifier(b), style);
  return aCols
    .map((c, k) => `${qa}.${quoteIfNeeded(c, style)} = ${qb}.${quoteIfNeeded(bCols[k] ?? c, style)}`)
    .join(" AND ");
}

/** Relations between `joined` and `other`, oriented as (joined's columns, other's columns). */
function linksBetween(
  joined: TableInSql,
  other: TableInSql,
  relations: JoinRelation[],
  defaultSchema: string | null,
): { mine: string[]; theirs: string[]; virtual: boolean }[] {
  const out: { mine: string[]; theirs: string[]; virtual: boolean }[] = [];
  for (const r of relations) {
    if (refIs(joined, r.from, defaultSchema) && refIs(other, r.to, defaultSchema)) {
      out.push({ mine: r.fromColumns, theirs: r.toColumns, virtual: r.virtual });
    }
    // A self-reference matches both ways; list it once.
    else if (refIs(joined, r.to, defaultSchema) && refIs(other, r.from, defaultSchema)) {
      out.push({ mine: r.toColumns, theirs: r.fromColumns, virtual: r.virtual });
    }
  }
  return out;
}

const kindLabel = (virtual: boolean) => (virtual ? tr("er.virtualRelation") : tr("er.foreignKey"));

/** Conditions for `… JOIN joined ON |`, one per relation with an earlier table. */
export function onOptions(ctx: JoinContext, relations: JoinRelation[], style: QuoteStyle, defaultSchema: string | null): JoinOption[] {
  const joined = ctx.joined;
  if (!joined) return [];
  const earlier = ctx.tables.slice(0, -1);
  const out: JoinOption[] = [];
  const seen = new Set<string>();
  // Nearest tables first: they are the likelier partner.
  for (const other of [...earlier].reverse()) {
    for (const l of linksBetween(joined, other, relations, defaultSchema)) {
      const text = condition(joined, l.mine, other, l.theirs, style);
      if (seen.has(text)) continue;
      seen.add(text);
      out.push({ apply: text, label: text, detail: kindLabel(l.virtual) });
    }
  }
  return out;
}

/** A short alias from a table name: `order_items` → `oi`, `customers` → `c`; never one in use. */
export function aliasFor(name: string, taken: Set<string>): string {
  const words = name.split(/[_\s]+|(?<=[a-z])(?=[A-Z])/).filter(Boolean);
  let base = words.map((w) => w[0]).join("").toLowerCase().replace(/[^a-z0-9_]/g, "");
  if (!base || !/^[a-z_]/.test(base)) base = "t";
  if (KEYWORDS.has(base.toUpperCase())) base = `${base}1`;
  let alias = base;
  for (let n = 2; taken.has(alias.toLowerCase()); n++) alias = `${base}${n}`;
  return alias;
}

/** Tables to join after `JOIN |`: each table related to one already there, with its ON condition. */
export function joinTableOptions(
  ctx: JoinContext,
  relations: JoinRelation[],
  style: QuoteStyle,
  defaultSchema: string | null,
): JoinOption[] {
  const taken = new Set(ctx.tables.map((t) => qualifier(t).toLowerCase()));
  const out: JoinOption[] = [];
  const seen = new Set<string>();
  for (const other of [...ctx.tables].reverse()) {
    for (const r of relations) {
      // `other` references `target` or `target` references `other`.
      const pairs: { target: JoinTable; mine: string[]; theirs: string[] }[] = [];
      if (refIs(other, r.from, defaultSchema)) pairs.push({ target: r.to, mine: r.toColumns, theirs: r.fromColumns });
      if (refIs(other, r.to, defaultSchema)) pairs.push({ target: r.from, mine: r.fromColumns, theirs: r.toColumns });
      for (const p of pairs) {
        const alias = aliasFor(p.target.name, taken);
        const showSchema = p.target.schema !== null && p.target.schema !== defaultSchema;
        const tableText =
          (showSchema ? `${quoteIfNeeded(p.target.schema!, style)}.` : "") + quoteIfNeeded(p.target.name, style);
        const joined: TableInSql = { schema: p.target.schema, name: p.target.name, alias };
        const cond = condition(joined, p.mine, other, p.theirs, style);
        const apply = `${tableText} ${alias} ON ${cond}`;
        if (seen.has(apply)) continue;
        seen.add(apply);
        out.push({ apply, label: apply, detail: kindLabel(r.virtual) });
      }
    }
  }
  return out;
}
