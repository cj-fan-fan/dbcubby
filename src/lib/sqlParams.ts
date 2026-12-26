/**
 * Parameter placeholders in the statements about to run, filled in a small panel and sent
 * with the driver's parameter binding (never written into the SQL):
 *
 * - MySQL, SQLite: `:name` and `?` (SQLite also `?NNN`);
 * - PostgreSQL: `:name` and `$1`; `?` is a jsonb operator there, `::type` a cast, `$$` a body,
 *   `a[1:n]` a slice.
 *
 * Strings, comments, quoted identifiers, MySQL `:=` and `@variables` are not placeholders
 * (the shared tokenizer knows them). Statements that carry their own parameters are left
 * alone: PREPARE, CREATE FUNCTION / PROCEDURE (`RETURN $1 + 1`), DO.
 *
 * The SQL sent keeps the statement's text and only rewrites the placeholders to the driver's
 * positional form: `$n` for PostgreSQL (one number per name), `?` for MySQL / SQLite (one value
 * per occurrence).
 */
import { asLiteral, PARAM_VALUES, secretName, textsWithSecrets } from "./keptLocally";
import type { Dialect } from "./sql";
import type { DbKind } from "./types";
import { isKw, tokenizeSql } from "./sqlTokens";
import { tr } from "@/i18n";

export type ParamType = "text" | "number" | "bool" | "datetime" | "null";

export const PARAM_TYPES: { type: ParamType; label: string }[] = [
  { type: "text", get label() { return tr("library.textKind"); } },
  { type: "number", get label() { return tr("library.number"); } },
  { type: "bool", get label() { return tr("library.boolean"); } },
  { type: "datetime", get label() { return tr("library.dateTime"); } },
  { type: "null", label: "NULL" },
];

export interface ParamValue {
  type: ParamType;
  value: string;
}

/** One placeholder occurrence. `name` is what the panel asks for: `:id`, `$1`, `?1`. */
export interface Placeholder {
  name: string;
  from: number;
  to: number;
}

/** A parameter as sent to the backend (bind order). */
export interface QueryParam {
  name: string;
  type: ParamType;
  value: string;
}

/** What a statement with placeholders is sent as. */
export interface BoundStatement {
  sql: string;
  params: QueryParam[];
}

/** Statements whose `$1` / `?` belong to something else (a prepared statement, a function body). */
function ownsParameters(sql: string, dialect: Dialect): boolean {
  const toks = tokenizeSql(sql.slice(0, 400), dialect);
  let i = 0;
  if (isKw(toks[i], "PREPARE") || isKw(toks[i], "DO") || isKw(toks[i], "DEALLOCATE") || isKw(toks[i], "EXECUTE")) return true;
  if (!isKw(toks[i], "CREATE")) return false;
  i++;
  if (isKw(toks[i], "OR") && isKw(toks[i + 1], "REPLACE")) i += 2;
  while (toks[i]?.kind === "word" && ["DEFINER", "TEMP", "TEMPORARY", "CONSTRAINT", "AGGREGATE", "TRUSTED", "PROCEDURAL"].includes(toks[i].up)) {
    i++;
    if (toks[i - 1].up === "DEFINER" && toks[i]?.text === "=") i += 2; // DEFINER = user@host
  }
  return toks[i]?.kind === "word" && ["FUNCTION", "PROCEDURE", "TRIGGER", "RULE", "EVENT", "LANGUAGE"].includes(toks[i].up);
}

/**
 * Placeholders of one statement. `positional` numbers the bare `?` of a whole run (pass the
 * running count, it is advanced).
 */
export function findPlaceholders(sql: string, dialect: Dialect, positional = { n: 0 }): Placeholder[] {
  if (dialect === "generic") return [];
  if (!/[?:$]/.test(sql) || ownsParameters(sql, dialect)) return [];
  const out: Placeholder[] = [];
  for (const t of tokenizeSql(sql, dialect)) {
    if (t.kind !== "param") continue;
    if (t.text === "?") out.push({ name: `?${++positional.n}`, from: t.from, to: t.to });
    else out.push({ name: t.text, from: t.from, to: t.to });
  }
  return out;
}

/** Distinct names in first-seen order (what the panel lists). */
export function placeholderNames(list: Placeholder[]): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const p of list) {
    if (!seen.has(p.name)) {
      seen.add(p.name);
      out.push(p.name);
    }
  }
  return out;
}

/** The statement rewritten to the driver's positional placeholders, and the values in bind order. */
export function bindStatement(sql: string, dialect: Dialect, found: Placeholder[], values: Record<string, ParamValue>): BoundStatement {
  const params: QueryParam[] = [];
  let out = "";
  let at = 0;
  if (dialect === "postgres") {
    // `$n` stays; names get the next free numbers.
    const numbers = new Map<string, number>();
    let max = 0;
    for (const p of found) if (/^\$\d+$/.test(p.name)) max = Math.max(max, Number(p.name.slice(1)));
    for (let k = 1; k <= max; k++) numbers.set(`$${k}`, k);
    for (const p of found) {
      if (!numbers.has(p.name)) numbers.set(p.name, ++max);
      out += sql.slice(at, p.from) + `$${numbers.get(p.name)}`;
      at = p.to;
    }
    out += sql.slice(at);
    const byNumber = [...numbers.entries()].sort((a, b) => a[1] - b[1]);
    for (const [name] of byNumber) {
      const v = values[name] ?? { type: "null", value: "" };
      params.push({ name, type: v.type, value: v.value });
    }
    return { sql: out, params };
  }
  for (const p of found) {
    out += sql.slice(at, p.from) + "?";
    at = p.to;
    const v = values[p.name] ?? { type: "null", value: "" };
    params.push({ name: p.name, type: v.type, value: v.value });
  }
  out += sql.slice(at);
  return { sql: out, params };
}

const NUMBER = /^[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?$/;
const DATETIME = /^\d{4}-\d{2}-\d{2}([ T]\d{2}:\d{2}(:\d{2}(\.\d{1,9})?)?)?(Z|[+-]\d{2}(:?\d{2})?)?$/;

/** Why the value cannot be sent as its type, or `null`. */
export function checkParam(v: ParamValue): string | null {
  const s = v.value.trim();
  switch (v.type) {
    case "number":
      return NUMBER.test(s) ? null : tr("run.notNumber");
    case "bool":
      return /^(true|false)$/i.test(s) ? null : tr("run.onlyTrueFalse");
    case "datetime":
      return DATETIME.test(s) ? null : tr("run.format");
    default:
      return null;
  }
}

// ---- Last values, per connection and name ----------------------------------------------------

const KEY = (connId: string) => `${PARAM_VALUES}${connId}`;
const MAX_REMEMBERED = 200;

export function rememberedValues(connId: string): Record<string, ParamValue> {
  try {
    const raw = JSON.parse(localStorage.getItem(KEY(connId)) ?? "{}") as Record<string, ParamValue>;
    return raw && typeof raw === "object" ? raw : {};
  } catch {
    return {};
  }
}

/**
 * Remembers the values given, except those that may be passwords (1.17.0): named like one
 * (`secretName`), holding one (`postgres://u:pw@…`), or any value of statements that take a
 * password (`IDENTIFIED BY :p`, `PASSWORD $1`; `probes`: the statements with each placeholder as
 * a string, see [`probeStatements`]). Those are dropped from what was remembered before, too.
 */
export async function rememberValues(connId: string, values: Record<string, ParamValue>, kind: DbKind, probes: string[] = []) {
  const names = Object.keys(values);
  const asked = await textsWithSecrets(kind === "redis" || kind === "mongodb" ? "postgres" : kind, [...probes, ...names.map((n) => asLiteral(values[n].value))]);
  // Not told: nothing new is kept.
  if (!asked) return;
  const inStatement = asked.slice(0, probes.length).some(Boolean);
  const secret = new Set(names.filter((n, i) => inStatement || secretName(n) || asked[probes.length + i]));
  try {
    const all = { ...rememberedValues(connId) };
    for (const [k, v] of Object.entries(values)) {
      delete all[k];
      if (!secret.has(k)) all[k] = v;
    }
    const keys = Object.keys(all);
    for (const k of keys.slice(0, Math.max(0, keys.length - MAX_REMEMBERED))) delete all[k];
    localStorage.setItem(KEY(connId), JSON.stringify(all));
  } catch {
    // A full or blocked storage only costs the pre-filled values.
  }
}

/** The statements with every placeholder as a string, `'?'`: whether one stands where a
 * password goes is then the history's rule (`IDENTIFIED BY '?'` is hidden there). */
export function probeStatements(statements: string[], found: Placeholder[][]): string[] {
  return statements.flatMap((sql, i) => {
    const ps = [...(found[i] ?? [])].sort((a, b) => b.from - a.from);
    if (ps.length === 0) return [];
    let out = sql;
    for (const p of ps) out = `${out.slice(0, p.from)}'?'${out.slice(p.to)}`;
    return [out];
  });
}

export function forgetValues(connId: string) {
  try {
    localStorage.removeItem(KEY(connId));
  } catch {
    // ignore
  }
}
