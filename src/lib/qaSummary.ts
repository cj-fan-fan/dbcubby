// 问答模式 (1.14.0): the one-line conclusion, filled in here from the AI's pattern and the
// result. The AI never sees the result for this (it writes placeholders such as {new_users},
// {max.amount}); the filled sentence is only shown and kept in this window — it is never sent
// back to the AI, not even with a follow-up question.
import { locale } from "@/i18n";
import type { Cell, ColumnMeta } from "@/lib/types";

const AGGS = ["first", "last", "max", "min", "sum", "avg", "change", "changePct"] as const;
type Agg = (typeof AGGS)[number];

/** At most this many characters of a text value go into the sentence. */
const MAX_TEXT = 80;

function cellText(c: Cell | undefined): string | null {
  if (c === null || c === undefined) return null;
  if (typeof c === "string") return c;
  return null;
}

function num(c: Cell | undefined): number | null {
  const s = cellText(c);
  if (s === null || s.trim() === "") return null;
  const n = Number(s);
  return Number.isFinite(n) ? n : null;
}

export function formatNum(n: number, pct = false): string {
  const abs = Math.abs(n);
  const digits = pct ? 1 : Number.isInteger(n) ? 0 : abs >= 1 ? 2 : 4;
  const s = new Intl.NumberFormat(locale(), { maximumFractionDigits: digits }).format(n);
  return pct ? `${s}%` : s;
}

function column(columns: ColumnMeta[], name: string): number {
  const exact = columns.findIndex((c) => c.name === name);
  if (exact >= 0) return exact;
  const lower = name.toLowerCase();
  return columns.findIndex((c) => c.name.toLowerCase() === lower);
}

function value(c: Cell | undefined, meta: ColumnMeta | undefined): string | null {
  if (meta?.kind === "number") {
    const n = num(c);
    return n === null ? null : formatNum(n);
  }
  const s = cellText(c);
  if (s === null) return null;
  return s.length > MAX_TEXT ? `${s.slice(0, MAX_TEXT)}…` : s;
}

function aggregate(agg: Agg, rows: Cell[][], i: number, meta: ColumnMeta | undefined): string | null {
  if (agg === "first") return value(rows[0]?.[i], meta);
  if (agg === "last") return value(rows[rows.length - 1]?.[i], meta);
  const nums = rows.map((r) => num(r[i]));
  if (nums.some((n) => n === null) || nums.length === 0) return null;
  const ns = nums as number[];
  switch (agg) {
    case "max":
      return formatNum(Math.max(...ns));
    case "min":
      return formatNum(Math.min(...ns));
    case "sum":
      return formatNum(ns.reduce((a, b) => a + b, 0));
    case "avg":
      return formatNum(ns.reduce((a, b) => a + b, 0) / ns.length);
    case "change": {
      if (ns.length < 2) return null;
      const d = ns[ns.length - 1] - ns[0];
      return (d > 0 ? "+" : "") + formatNum(d);
    }
    case "changePct": {
      if (ns.length < 2 || ns[0] === 0) return null;
      const d = ((ns[ns.length - 1] - ns[0]) / Math.abs(ns[0])) * 100;
      return (d > 0 ? "+" : "") + formatNum(d, true);
    }
  }
}

/**
 * The conclusion from `pattern` and the result, or `null` when it can't be filled in honestly
 * (a placeholder naming a column that isn't there, a total over text, a value hidden or missing,
 * a single-row placeholder over several rows): the view then shows the row count instead of a
 * sentence that may be wrong. `truncated`: only the first rows are here, so totals over them
 * would be wrong and aren't filled in.
 */
export function fillSummary(pattern: string, columns: ColumnMeta[], rows: Cell[][], truncated = false): string | null {
  if (!pattern.trim()) return null;
  let ok = true;
  const out = pattern.replace(/\{([^{}]{1,120})\}/g, (_, raw: string) => {
    const key = raw.trim();
    if (key === "rows") {
      if (truncated) ok = false;
      return formatNum(rows.length);
    }
    const dot = key.indexOf(".");
    const head = dot > 0 ? key.slice(0, dot) : "";
    if ((AGGS as readonly string[]).includes(head)) {
      const i = column(columns, key.slice(dot + 1));
      const agg = head as Agg;
      // Totals over the first rows only would be wrong; first stays right.
      if (i < 0 || rows.length === 0 || (truncated && agg !== "first")) {
        ok = false;
        return "";
      }
      const v = aggregate(agg, rows, i, columns[i]);
      if (v === null) ok = false;
      return v ?? "";
    }
    const i = column(columns, key);
    if (i < 0 || rows.length !== 1) {
      ok = false;
      return "";
    }
    const v = value(rows[0][i], columns[i]);
    if (v === null) ok = false;
    return v ?? "";
  });
  if (!ok || /[{}]/.test(out)) return null;
  return out.trim();
}
