// 显示规则 (1.15.0): how a cell's stored value is shown — the meaning noted for a value
// (`1` → 已付款), money stored in cents shown in yuan or dollars, a Unix timestamp shown as a local date.
// Only from rules the owner wrote down (notes, display rules); nothing is guessed. Display only:
// the value that is edited, copied, filtered on, exported or sent anywhere stays the raw one.
import type { DisplayRule, TableDisplay } from "@/lib/types";

const DECIMAL = /^(-?)(\d+)(?:\.(\d+))?$/;
const POW10: Record<number, number> = { 1: 0, 10: 1, 100: 2, 1000: 3, 10000: 4 };

/** `12345` with divisor 100 → `123.45` (exact: string arithmetic, no floating point). */
export function shiftDecimal(raw: string, divisor: number): { sign: string; int: string; frac: string } | null {
  const digits = POW10[divisor];
  if (digits === undefined) return null;
  const m = DECIMAL.exec(raw.trim());
  if (!m) return null;
  const [, sign = "", int = "", frac = ""] = m;
  if (int.length + frac.length > 40) return null;
  let all = int + frac;
  let point = int.length - digits;
  if (point < 1) {
    all = "0".repeat(1 - point) + all;
    point = 1;
  }
  const i = all.slice(0, point).replace(/^0+(?=\d)/, "");
  // At least as many decimals as the divisor has zeros (12.30); extra trailing zeros trimmed.
  let f = all.slice(point);
  while (f.length > digits && f.endsWith("0")) f = f.slice(0, -1);
  const zero = /^0*$/.test(i + f);
  return { sign: zero ? "" : sign, int: i, frac: f };
}

/** A currency code the rule may carry (ISO 4217: three capital letters). */
const CURRENCY = /^[A-Z]{3}$/;

/**
 * An amount stored in the smallest unit, shown divided by `divisor`. With `currency` (`CNY`,
 * `USD`…) the sign and its place come from `Intl.NumberFormat` for the interface language
 * (`¥12.30` / `CN¥12.30`, `US$12.30` / `$12.30`); the digits are always the exact ones worked
 * out above, never a floating-point number. `symbol` is how the first 1.15.0 builds stored a
 * rule: put in front as it was.
 */
export function formatMoney(raw: string, rule: { divisor: number; currency?: string | null; symbol?: string | null }, locale: string): string | undefined {
  const n = shiftDecimal(raw, rule.divisor);
  if (!n) return undefined;
  let grouped: string;
  try {
    grouped = new Intl.NumberFormat(locale, { useGrouping: true }).format(BigInt(n.int));
  } catch {
    grouped = n.int;
  }
  const sep = (() => {
    try {
      return new Intl.NumberFormat(locale).formatToParts(1.5).find((p) => p.type === "decimal")?.value ?? ".";
    } catch {
      return ".";
    }
  })();
  const number = `${grouped}${n.frac ? sep + n.frac : ""}`;
  if (rule.currency && CURRENCY.test(rule.currency)) {
    try {
      // The pattern of a sample amount with this sign; its number is replaced by ours.
      const parts = new Intl.NumberFormat(locale, { style: "currency", currency: rule.currency }).formatToParts(n.sign ? -1.5 : 1.5);
      let out = "";
      let placed = false;
      for (const p of parts) {
        if (p.type === "integer" || p.type === "group" || p.type === "decimal" || p.type === "fraction") {
          if (!placed) out += number;
          placed = true;
        } else {
          out += p.value;
        }
      }
      if (placed) return out;
    } catch {
      // An unknown code: the number with the code after it.
    }
    return `${n.sign}${number} ${rule.currency}`;
  }
  return `${n.sign}${rule.symbol ?? ""}${number}`;
}

const MAX_MS = 8.64e15;

/** A Unix timestamp as a local date and time; `undefined` if it isn't one. */
export function formatEpoch(raw: string, unit: "s" | "ms" | "us", locale: string): string | undefined {
  const t = raw.trim();
  if (!/^-?\d{1,20}(\.\d+)?$/.test(t)) return undefined;
  const n = Number(t);
  const ms = unit === "s" ? n * 1000 : unit === "ms" ? n : n / 1000;
  if (!Number.isFinite(ms) || Math.abs(ms) > MAX_MS) return undefined;
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return undefined;
  try {
    return new Intl.DateTimeFormat(locale, {
      year: "numeric",
      month: "2-digit",
      day: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
      hourCycle: "h23",
    }).format(d);
  } catch {
    return d.toISOString();
  }
}

/** One column's display: the noted value meanings, else its rule. */
export function showValue(raw: string, values: readonly (readonly [string, string])[] | undefined, rule: DisplayRule | undefined, locale: string): string | undefined {
  const label = values?.find(([v]) => v === raw)?.[1];
  if (label) return label;
  if (!rule) return undefined;
  if (rule.kind === "money") return formatMoney(raw, rule, locale);
  if (rule.kind === "epoch") return formatEpoch(raw, rule.unit, locale);
  return undefined;
}

/** The display entry of a table (schema `null` matches a missing schema). */
export function tableDisplay(list: readonly TableDisplay[] | undefined, schema: string | null, table: string): TableDisplay | undefined {
  return list?.find((d) => d.table === table && (d.schema ?? null) === (schema ?? null));
}
