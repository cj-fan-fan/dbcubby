/**
 * 结果对比: two query results (same or different connections) side by side. Rows are paired
 * by key columns when some are chosen — added, deleted and changed rows, with the changed
 * cells — and otherwise compared as whole rows, duplicates counted (a multiset).
 *
 * Values are compared in a normal form like the data comparison's (`data_diff/value.rs`):
 * `1.50` = `1.5`, `t` = `true` = `1` for booleans, JSON key order and spacing ignored,
 * `2024-01-02T03:04` = `2024-01-02 03:04`; NULL never equals `''`. Runs in slices that give
 * the event loop back, so the UI stays responsive on large results.
 */
import { DIFFERENT, ONLY_SOURCE, ONLY_TARGET, type RowOut } from "./dataDiff";
import type { Cell, ColumnMeta, ValueKind } from "./types";

export interface DiffSide {
  columns: ColumnMeta[];
  rows: Cell[][];
}

export interface DiffColumn {
  name: string;
  kind: ValueKind;
  key: boolean;
}

export interface ResultDiffCounts {
  same: number;
  /** Only in A (left): deleted. */
  onlyA: number;
  /** Only in B (right): added. */
  onlyB: number;
  changed: number;
}

export interface ResultDiff {
  /** Compared columns (A's order); `RowOut.src` / `tgt` hold A's / B's values in this order. */
  columns: DiffColumn[];
  /** Columns only one side has (not compared). */
  onlyA: string[];
  onlyB: string[];
  /** Rows that differ: A-only (`ONLY_SOURCE`), B-only (`ONLY_TARGET`), changed (`DIFFERENT`). */
  rows: RowOut[];
  counts: ResultDiffCounts;
  /** Key columns used (empty: whole rows). */
  keys: string[];
  /** Key values that occur more than once on a side (paired in order). */
  duplicateKeys: number;
  elapsedMs: number;
}

const NULL = "\u0000N";
const SEP = "\u0001";

/** Exact decimal normal form (no rounding): sign, no leading / trailing zeros. */
function canonNumber(s: string): string {
  const t = s.trim();
  const m = /^([+-]?)(\d*)(?:\.(\d*))?$/.exec(t);
  if (!m) {
    // Exponents, NaN, Infinity: the float's shortest form.
    const n = Number(t);
    return t !== "" && !Number.isNaN(n) ? String(n) : t;
  }
  const int = m[2].replace(/^0+/, "");
  const frac = (m[3] ?? "").replace(/0+$/, "");
  if (!int && !frac) return m[2] || m[3] ? "0" : t;
  return `${m[1] === "-" ? "-" : ""}${int || "0"}${frac ? `.${frac}` : ""}`;
}

function canonBool(s: string): string {
  switch (s.trim().toLowerCase()) {
    case "t":
    case "true":
    case "1":
    case "y":
    case "yes":
    case "on":
      return "1";
    case "f":
    case "false":
    case "0":
    case "n":
    case "no":
    case "off":
      return "0";
    default:
      return s;
  }
}

function sortKeys(v: unknown): unknown {
  if (Array.isArray(v)) return v.map(sortKeys);
  if (v && typeof v === "object") {
    const o: Record<string, unknown> = {};
    for (const k of Object.keys(v).sort()) o[k] = sortKeys((v as Record<string, unknown>)[k]);
    return o;
  }
  return v;
}

function canonJson(s: string): string {
  try {
    return JSON.stringify(sortKeys(JSON.parse(s)));
  } catch {
    return s;
  }
}

type Canon = (v: Cell) => string;

/** The normal form of a column's values, from the kinds the two sides report. */
export function canonFor(a: ValueKind, b: ValueKind): Canon {
  const has = (k: ValueKind) => a === k || b === k;
  const text: (s: string) => string = has("bool")
    ? canonBool
    : has("number")
      ? canonNumber
      : has("json")
        ? canonJson
        : has("temporal")
          ? (s) => s.replace("T", " ")
          : (s) => s;
  return (v) => (v === null ? NULL : typeof v === "string" ? text(v) : `\u0000B${v.blob.len}:${v.blob.hex}`);
}

/** Gives the event loop a turn (faster than `setTimeout(0)`, which is clamped). */
function yieldToUi(): Promise<void> {
  return new Promise((resolve) => {
    if (typeof MessageChannel === "undefined") return void setTimeout(resolve, 0);
    const ch = new MessageChannel();
    ch.port1.onmessage = () => resolve();
    ch.port2.postMessage(null);
  });
}

export class DiffCancelled extends Error {}

/** Column pairs by name: exact first, then ignoring case. */
export function matchColumns(a: ColumnMeta[], b: ColumnMeta[]): { pairs: [number, number][]; onlyA: string[]; onlyB: string[] } {
  const used = new Set<number>();
  const pairs: [number, number][] = [];
  const onlyA: string[] = [];
  for (const [i, c] of a.entries()) {
    let j = b.findIndex((x, k) => !used.has(k) && x.name === c.name);
    if (j < 0) j = b.findIndex((x, k) => !used.has(k) && x.name.toLowerCase() === c.name.toLowerCase());
    if (j < 0) onlyA.push(c.name);
    else {
      used.add(j);
      pairs.push([i, j]);
    }
  }
  return { pairs, onlyA, onlyB: b.flatMap((c, k) => (used.has(k) ? [] : [c.name])) };
}

/**
 * Compares `a` (left, before) with `b` (right, after). `keys`: names of compared columns
 * that pair rows; empty compares whole rows. `cancelled` is polled between slices.
 */
export async function diffResults(
  a: DiffSide,
  b: DiffSide,
  keys: string[],
  { cancelled = () => false, sliceMs = 12 }: { cancelled?: () => boolean; sliceMs?: number } = {},
): Promise<ResultDiff> {
  const t0 = performance.now();
  const { pairs, onlyA, onlyB } = matchColumns(a.columns, b.columns);
  const keySet = new Set(keys);
  const columns: DiffColumn[] = pairs.map(([i]) => ({ name: a.columns[i].name, kind: a.columns[i].kind, key: keySet.has(a.columns[i].name) }));
  const canon = pairs.map(([i, j]) => canonFor(a.columns[i].kind, b.columns[j].kind));
  const keyCols = columns.flatMap((c, n) => (c.key ? [n] : []));
  const valueCols = columns.flatMap((c, n) => (c.key ? [] : [n]));
  const pick = (row: Cell[], side: 0 | 1): Cell[] => pairs.map((p) => row[p[side]] ?? null);
  const sig = (row: Cell[], side: 0 | 1, cols: number[]) => {
    let s = "";
    for (const n of cols) s += canon[n](row[pairs[n][side]] ?? null) + SEP;
    return s;
  };

  let deadline = performance.now() + sliceMs;
  const tick = async (k: number) => {
    if ((k & 511) !== 0 || performance.now() < deadline) return;
    await yieldToUi();
    if (cancelled()) throw new DiffCancelled();
    deadline = performance.now() + sliceMs;
  };

  const matchCols = keyCols.length ? keyCols : columns.map((_, n) => n);
  // B's rows by signature (key or whole row), in order: duplicates pair up first come first.
  const index = new Map<string, number[]>();
  let duplicateKeys = 0;
  for (let k = 0; k < b.rows.length; k++) {
    await tick(k);
    const s = sig(b.rows[k], 1, matchCols);
    const list = index.get(s);
    if (list) {
      if (keyCols.length && list.length === 1) duplicateKeys++;
      list.push(k);
    } else index.set(s, [k]);
  }
  const taken = new Map<string, number>();
  const rows: RowOut[] = [];
  const counts: ResultDiffCounts = { same: 0, onlyA: 0, onlyB: 0, changed: 0 };
  const usedB = new Uint8Array(b.rows.length);
  let seq = 0;
  for (let k = 0; k < a.rows.length; k++) {
    await tick(k);
    const row = a.rows[k];
    const s = sig(row, 0, matchCols);
    const list = index.get(s);
    const at = taken.get(s) ?? 0;
    if (!list || at >= list.length) {
      counts.onlyA++;
      rows.push({ seq: seq++, kind: ONLY_SOURCE, picked: false, src: pick(row, 0), tgt: null, cols: [] });
      continue;
    }
    taken.set(s, at + 1);
    const other = b.rows[list[at]];
    usedB[list[at]] = 1;
    if (!keyCols.length) {
      counts.same++;
      continue;
    }
    const changed: number[] = [];
    for (const n of valueCols) {
      if (canon[n](row[pairs[n][0]] ?? null) !== canon[n](other[pairs[n][1]] ?? null)) changed.push(n);
    }
    if (changed.length === 0) counts.same++;
    else {
      counts.changed++;
      rows.push({ seq: seq++, kind: DIFFERENT, picked: false, src: pick(row, 0), tgt: pick(other, 1), cols: changed });
    }
  }
  for (let k = 0; k < b.rows.length; k++) {
    await tick(k);
    if (usedB[k]) continue;
    counts.onlyB++;
    rows.push({ seq: seq++, kind: ONLY_TARGET, picked: false, src: null, tgt: pick(b.rows[k], 1), cols: [] });
  }
  return { columns, onlyA, onlyB, rows, counts, keys: keyCols.map((n) => columns[n].name), duplicateKeys, elapsedMs: performance.now() - t0 };
}
