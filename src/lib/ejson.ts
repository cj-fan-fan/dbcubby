// MongoDB Extended JSON (relaxed) as it comes from the backend: parsing that keeps the
// exact number text (so `10.0` stays a double and Int64 never loses digits), display text
// for BSON types, short previews for nested values, and a token-level pretty printer used
// for the edit text.
import type { Cell, ColumnMeta, QueryResult, ValueKind } from "./types";
import { tr } from "@/i18n";

/** A parsed JSON value. Numbers keep their source text; objects keep their key order. */
export type JVal =
  | { t: "null" }
  | { t: "bool"; v: boolean }
  | { t: "num"; raw: string }
  | { t: "str"; v: string }
  | { t: "arr"; items: JVal[] }
  | { t: "obj"; entries: [string, JVal][] };

export function parseJson(src: string): JVal {
  let i = 0;
  const ws = () => {
    while (i < src.length && (src[i] === " " || src[i] === "\n" || src[i] === "\r" || src[i] === "\t")) i++;
  };
  const fail = (): never => {
    throw new Error(tr("mongo.couldntParseJSONPosition", { i }));
  };
  const str = (): string => {
    // Fast path through JSON.parse for the string token (handles every escape).
    const start = i;
    i++;
    while (i < src.length && src[i] !== '"') i += src[i] === "\\" ? 2 : 1;
    if (i >= src.length) fail();
    i++;
    return JSON.parse(src.slice(start, i)) as string;
  };
  const value = (): JVal => {
    ws();
    const c = src[i];
    if (c === "{") {
      i++;
      const entries: [string, JVal][] = [];
      ws();
      if (src[i] === "}") {
        i++;
        return { t: "obj", entries };
      }
      for (;;) {
        ws();
        if (src[i] !== '"') fail();
        const k = str();
        ws();
        if (src[i] !== ":") fail();
        i++;
        entries.push([k, value()]);
        ws();
        if (src[i] === ",") {
          i++;
          continue;
        }
        if (src[i] === "}") {
          i++;
          return { t: "obj", entries };
        }
        fail();
      }
    }
    if (c === "[") {
      i++;
      const items: JVal[] = [];
      ws();
      if (src[i] === "]") {
        i++;
        return { t: "arr", items };
      }
      for (;;) {
        items.push(value());
        ws();
        if (src[i] === ",") {
          i++;
          continue;
        }
        if (src[i] === "]") {
          i++;
          return { t: "arr", items };
        }
        fail();
      }
    }
    if (c === '"') return { t: "str", v: str() };
    if (src.startsWith("true", i)) {
      i += 4;
      return { t: "bool", v: true };
    }
    if (src.startsWith("false", i)) {
      i += 5;
      return { t: "bool", v: false };
    }
    if (src.startsWith("null", i)) {
      i += 4;
      return { t: "null" };
    }
    const m = /^-?\d+(\.\d+)?([eE][+-]?\d+)?/.exec(src.slice(i, i + 64));
    if (!m) fail();
    i += m![0].length;
    return { t: "num", raw: m![0] };
  };
  const v = value();
  ws();
  if (i !== src.length) fail();
  return v;
}

const get = (v: JVal, key: string): JVal | undefined =>
  v.t === "obj" ? v.entries.find(([k]) => k === key)?.[1] : undefined;
const strOf = (v: JVal | undefined): string | undefined => (v?.t === "str" ? v.v : undefined);

/** The BSON type behind an Extended JSON wrapper, or `null` for plain JSON. */
export type BsonKind =
  | "objectId"
  | "date"
  | "long"
  | "decimal"
  | "double"
  | "binary"
  | "uuid"
  | "timestamp"
  | "regex"
  | "minKey"
  | "maxKey"
  | "code"
  | "symbol"
  | "undefined";

export interface Special {
  kind: BsonKind;
  /** Shell-style text, e.g. `ObjectId("…")`. */
  shell: string;
  /** Short text for table cells, e.g. the hex id or the ISO date. */
  cell: string;
}

function base64ToHex(b64: string): string {
  try {
    const bin = atob(b64);
    let out = "";
    for (let k = 0; k < bin.length; k++) out += bin.charCodeAt(k).toString(16).padStart(2, "0");
    return out;
  } catch {
    return "";
  }
}

function uuidText(hex: string): string {
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

/** Recognises `{"$oid": …}`, `{"$date": …}` and the other single-purpose wrappers. */
export function special(v: JVal): Special | null {
  if (v.t !== "obj" || v.entries.length === 0 || v.entries.length > 2 || !v.entries[0][0].startsWith("$")) return null;
  const [k, inner] = v.entries[0];
  const one = v.entries.length === 1;
  switch (k) {
    case "$oid": {
      const s = strOf(inner);
      return one && s !== undefined ? { kind: "objectId", shell: `ObjectId("${s}")`, cell: s } : null;
    }
    case "$date": {
      if (!one) return null;
      let iso = strOf(inner);
      if (iso === undefined) {
        // Dates outside 1970–9999 come as `{"$date": {"$numberLong": "…"}}`.
        const ms = strOf(get(inner, "$numberLong"));
        if (ms === undefined) return null;
        const d = new Date(Number(ms));
        iso = Number.isNaN(d.getTime()) ? ms : d.toISOString();
      }
      return { kind: "date", shell: `ISODate("${iso}")`, cell: iso };
    }
    case "$numberLong": {
      const s = strOf(inner);
      return one && s !== undefined ? { kind: "long", shell: `NumberLong("${s}")`, cell: s } : null;
    }
    case "$numberDecimal": {
      const s = strOf(inner);
      return one && s !== undefined ? { kind: "decimal", shell: `NumberDecimal("${s}")`, cell: s } : null;
    }
    case "$numberDouble": {
      const s = strOf(inner);
      return one && s !== undefined ? { kind: "double", shell: s, cell: s } : null;
    }
    case "$numberInt": {
      const s = strOf(inner);
      return one && s !== undefined ? { kind: "double", shell: s, cell: s } : null;
    }
    case "$binary": {
      if (!one) return null;
      const b64 = strOf(get(inner, "base64")) ?? "";
      const sub = strOf(get(inner, "subType")) ?? "00";
      const hex = base64ToHex(b64);
      if ((sub === "04" || sub === "4") && hex.length === 32) {
        const u = uuidText(hex);
        return { kind: "uuid", shell: `UUID("${u}")`, cell: u };
      }
      const n = hex.length / 2;
      const subN = Number.parseInt(sub, 16) || 0;
      const preview = hex.slice(0, 32).toUpperCase();
      return {
        kind: "binary",
        shell: `BinData(${subN}, "${b64}")`,
        cell: `[${n} B] 0x${preview}${hex.length > 32 ? "…" : ""}`,
      };
    }
    case "$timestamp": {
      const t = get(inner, "t");
      const i = get(inner, "i");
      if (!one || t?.t !== "num" || i?.t !== "num") return null;
      return { kind: "timestamp", shell: `Timestamp({ t: ${t.raw}, i: ${i.raw} })`, cell: `Timestamp(${t.raw}, ${i.raw})` };
    }
    case "$regularExpression": {
      const p = strOf(get(inner, "pattern"));
      if (!one || p === undefined) return null;
      const text = `/${p}/${strOf(get(inner, "options")) ?? ""}`;
      return { kind: "regex", shell: text, cell: text };
    }
    case "$minKey":
      return one ? { kind: "minKey", shell: "MinKey()", cell: "MinKey" } : null;
    case "$maxKey":
      return one ? { kind: "maxKey", shell: "MaxKey()", cell: "MaxKey" } : null;
    case "$code": {
      const s = strOf(inner);
      return s !== undefined ? { kind: "code", shell: `Code(${JSON.stringify(s)})`, cell: s } : null;
    }
    case "$symbol": {
      const s = strOf(inner);
      return one && s !== undefined ? { kind: "symbol", shell: JSON.stringify(s), cell: s } : null;
    }
    case "$undefined":
      return one ? { kind: "undefined", shell: "undefined", cell: "undefined" } : null;
    default:
      return null;
  }
}

const IDENT = /^[A-Za-z_$][A-Za-z0-9_$]*$/;
export const keyText = (k: string) => (IDENT.test(k) ? k : JSON.stringify(k));

/**
 * One-line shell-style text of a value, cut at about `max` characters:
 * `{ name: "Ann", tags: ["a", "b"], at: ISODate("…") }`.
 */
export function preview(v: JVal, max = 160): string {
  let out = "";
  const walk = (x: JVal) => {
    if (out.length > max) return;
    const sp = special(x);
    if (sp) {
      out += sp.shell;
      return;
    }
    switch (x.t) {
      case "null":
        out += "null";
        break;
      case "bool":
        out += String(x.v);
        break;
      case "num":
        out += x.raw;
        break;
      case "str":
        out += JSON.stringify(x.v.length > max ? `${x.v.slice(0, max)}…` : x.v);
        break;
      case "arr":
        out += "[";
        x.items.forEach((item, idx) => {
          if (out.length > max) return;
          if (idx) out += ", ";
          walk(item);
        });
        out += "]";
        break;
      case "obj":
        if (x.entries.length === 0) {
          out += "{}";
          break;
        }
        out += "{ ";
        x.entries.forEach(([k, item], idx) => {
          if (out.length > max) return;
          if (idx) out += ", ";
          out += `${keyText(k)}: `;
          walk(item);
        });
        out += " }";
        break;
    }
  };
  walk(v);
  return out.length > max ? `${out.slice(0, max)}…` : out;
}

/** Text for a table cell, and what kind of value it is (for alignment and color). */
export function cellText(v: JVal): { text: string; kind: ValueKind } {
  const sp = special(v);
  if (sp) {
    const kind: ValueKind =
      sp.kind === "date" || sp.kind === "timestamp"
        ? "temporal"
        : sp.kind === "long" || sp.kind === "decimal" || sp.kind === "double"
          ? "number"
          : sp.kind === "binary"
            ? "binary"
            : "other";
    return { text: sp.cell, kind };
  }
  switch (v.t) {
    case "null":
      return { text: "null", kind: "other" };
    case "bool":
      return { text: String(v.v), kind: "bool" };
    case "num":
      return { text: v.raw, kind: "number" };
    case "str":
      return { text: v.v, kind: "text" };
    case "arr":
    case "obj":
      return { text: preview(v, 200), kind: "json" };
  }
}

/** Short type label for the JSON tree and tooltips. */
export function typeLabel(v: JVal): string {
  const sp = special(v);
  if (sp) {
    return {
      objectId: "ObjectId",
      date: "Date",
      long: "Int64",
      decimal: "Decimal128",
      double: "Double",
      binary: "Binary",
      uuid: "UUID",
      timestamp: "Timestamp",
      regex: "Regex",
      minKey: "MinKey",
      maxKey: "MaxKey",
      code: "Code",
      symbol: "Symbol",
      undefined: "Undefined",
    }[sp.kind];
  }
  switch (v.t) {
    case "null":
      return "Null";
    case "bool":
      return "Boolean";
    case "num":
      return /[.eE]/.test(v.raw) ? "Double" : "Int32";
    case "str":
      return "String";
    case "arr":
      return "Array";
    case "obj":
      return "Object";
  }
}

/** Extended JSON of a document's `_id`, as the backend expects for replace / delete. */
export function idOf(doc: JVal): string | null {
  const id = get(doc, "_id");
  return id ? compact(id) : null;
}

/** Compact JSON text of a parsed value (numbers as they came). */
export function compact(v: JVal): string {
  switch (v.t) {
    case "null":
      return "null";
    case "bool":
      return String(v.v);
    case "num":
      return v.raw;
    case "str":
      return JSON.stringify(v.v);
    case "arr":
      return `[${v.items.map(compact).join(",")}]`;
    case "obj":
      return `{${v.entries.map(([k, x]) => `${JSON.stringify(k)}:${compact(x)}`).join(",")}}`;
  }
}

/**
 * Pretty-prints JSON text token by token, so number text is never touched. Small
 * Extended JSON wrappers stay on one line: `"_id": { "$oid": "…" }`.
 */
export function prettyJson(src: string, indent = "  "): string {
  let out = "";
  let depth = 0;
  let i = 0;
  const n = src.length;
  const nl = () => {
    out += `\n${indent.repeat(depth)}`;
  };
  /** End (exclusive) of the string token starting at `j` in `text`. */
  const skipString = (j: number, text = src) => {
    j++;
    while (j < text.length && text[j] !== '"') j += text[j] === "\\" ? 2 : 1;
    return j + 1;
  };
  /** End (exclusive) of the bracket group starting at `j`. */
  const groupEnd = (j: number) => {
    let d = 0;
    while (j < n) {
      const c = src[j];
      if (c === '"') {
        j = skipString(j);
        continue;
      }
      if (c === "{" || c === "[") d++;
      else if (c === "}" || c === "]") {
        d--;
        if (d === 0) return j + 1;
      }
      j++;
    }
    return n;
  };
  /** One-line form with a space after `:` and `,`. */
  const inline = (s: string) => {
    let o = "";
    for (let j = 0; j < s.length; ) {
      const c = s[j];
      if (c === '"') {
        const e = skipString(j, s);
        o += s.slice(j, e);
        j = e;
        continue;
      }
      if (c === " " || c === "\n" || c === "\t" || c === "\r") {
        j++;
        continue;
      }
      o += c === ":" ? ": " : c === "," ? ", " : c === "{" ? "{ " : c === "}" ? " }" : c;
      j++;
    }
    return o.replace(/\{ {2}\}/g, "{}");
  };

  while (i < n) {
    const c = src[i];
    if (c === '"') {
      const e = skipString(i);
      out += src.slice(i, e);
      i = e;
    } else if (c === "{" || c === "[") {
      const end = groupEnd(i);
      const body = src.slice(i, end);
      const empty = /^[[{]\s*[\]}]$/.test(body);
      const wrapper = c === "{" && /^\{\s*"\$/.test(body) && body.length <= 90;
      if (empty || wrapper) {
        out += empty ? (c === "{" ? "{}" : "[]") : inline(body);
        i = end;
        continue;
      }
      out += c;
      depth++;
      nl();
      i++;
    } else if (c === "}" || c === "]") {
      depth = Math.max(0, depth - 1);
      nl();
      out += c;
      i++;
    } else if (c === ",") {
      out += ",";
      nl();
      i++;
    } else if (c === ":") {
      out += ": ";
      i++;
    } else if (c === " " || c === "\n" || c === "\t" || c === "\r") {
      i++;
    } else {
      out += c;
      i++;
    }
  }
  return out;
}

/** Parsed documents plus a grid view of them (columns from the top-level fields). */
export interface DocGrid {
  parsed: JVal[];
  result: QueryResult;
  /** Some result is not a document: one column holding each whole value. */
  plain: boolean;
}

const SAMPLE = 200;

export function docsToGrid(docs: string[], elapsedMs = 0, hasMore = false): DocGrid {
  const parsed = docs.map((d) => {
    try {
      return parseJson(d);
    } catch {
      return { t: "str", v: d } as JVal;
    }
  });
  // Columns: top-level fields of the first documents, `_id` first, in first-seen order.
  const names: string[] = [];
  const seen = new Set<string>();
  const kinds = new Map<string, ValueKind>();
  for (const d of parsed.slice(0, SAMPLE)) {
    if (d.t !== "obj") continue;
    for (const [k, v] of d.entries) {
      if (!seen.has(k)) {
        seen.add(k);
        if (k === "_id") names.unshift(k);
        else names.push(k);
      }
      if (!kinds.has(k) && v.t !== "null") kinds.set(k, cellText(v).kind);
    }
  }
  // Fields that only appear in later documents still get a column.
  for (const d of parsed.slice(SAMPLE)) {
    if (d.t !== "obj") continue;
    for (const [k] of d.entries) {
      if (!seen.has(k)) {
        seen.add(k);
        names.push(k);
      }
    }
  }
  const plain = parsed.some((d) => d.t !== "obj");
  const columns: ColumnMeta[] = plain
    ? [{ name: tr("mongo.valueColumn"), typeName: "", kind: "json" }]
    : names.map((name) => ({ name, typeName: "", kind: kinds.get(name) ?? "other" }));
  const index = new Map(names.map((n, i) => [n, i]));
  const rows: Cell[][] = parsed.map((d) => {
    if (plain) return [d.t === "str" ? d.v : cellText(d).text];
    // `undefined` = field missing (shown empty), `null` = BSON null (shown NULL).
    const row: (Cell | undefined)[] = new Array(names.length).fill(undefined);
    if (d.t === "obj") {
      for (const [k, v] of d.entries) {
        const at = index.get(k);
        if (at !== undefined) row[at] = v.t === "null" ? null : cellText(v).text;
      }
    }
    return row as Cell[];
  });
  return {
    parsed,
    result: { columns, rows, hasMore, rowsAffected: null, isQuery: true, elapsedMs },
    plain,
  };
}

/** Pretty Extended JSON for one cell's full value (cell overlay); `column` null: the whole value. */
export function cellDetail(doc: JVal | undefined, column: string | null): string | undefined {
  if (!doc) return undefined;
  const v = column === null ? doc : doc.t === "obj" ? get(doc, column) : undefined;
  if (!v) return undefined;
  if (v.t === "str") return v.v;
  return prettyJson(compact(v));
}
