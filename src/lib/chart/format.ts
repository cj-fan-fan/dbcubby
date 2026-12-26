import { tr } from "@/i18n";
// Values for charts: parsing result cells into numbers and times, and formatting them back
// for axes and tooltips. Times are kept as "wall clock" milliseconds: a value without a zone
// is read as written (as if UTC) and shown with UTC getters, so 12:00 stays 12:00 whatever
// the Mac's time zone; a value with a zone keeps the offset it was written with (the first
// value's offset for a whole column), so the chart shows the same clock as the grid.

export const MINUTE = 60_000;
export const HOUR = 60 * MINUTE;
export const DAY = 24 * HOUR;
export const WEEK = 7 * DAY;

const TIME_RE =
  /^(-?\d{4,6})-(\d{1,2})-(\d{1,2})(?:[T ](\d{1,2}):(\d{2})(?::(\d{2})(?:[.,](\d{1,9}))?)?)?\s*(Z|[+-]\d{2}(?::?\d{2})?)?$/i;

/**
 * Wall-clock ms of a date / date-time text (as if UTC); NaN when it is not one.
 *
 * A value with a zone is placed by its instant and shown at offset `zone` (minutes east of
 * UTC; by default its own offset). A column passes the offset of its first value, so the
 * chart reads like the grid and a daylight-saving change can neither repeat nor skip an hour.
 */
export function parseTime(s: string, zone?: number): number {
  const m = TIME_RE.exec(s);
  if (!m) return NaN;
  const mo = +m[2];
  const d = +m[3];
  if (mo < 1 || mo > 12 || d < 1 || d > 31) return NaN;
  const frac = m[7] ? Number(`0.${m[7]}`) * 1000 : 0;
  const ms = Date.UTC(+m[1], mo - 1, d, m[4] ? +m[4] : 0, m[5] ? +m[5] : 0, m[6] ? +m[6] : 0, Math.floor(frac));
  if (!m[8]) return ms;
  const off = zoneMinutes(m[8]);
  return zone === undefined || zone === off ? ms : ms - off * MINUTE + zone * MINUTE;
}

/** Offset in minutes east of UTC of a value's zone; null when it has none or is not a time. */
export function timeZoneOf(s: string): number | null {
  const m = TIME_RE.exec(s);
  return m?.[8] ? zoneMinutes(m[8]) : null;
}

function zoneMinutes(z: string): number {
  if (z === "Z" || z === "z") return 0;
  const sign = z[0] === "-" ? -1 : 1;
  const digits = z.slice(1).replace(":", "");
  return sign * (+digits.slice(0, 2) * 60 + (digits.length > 2 ? +digits.slice(2, 4) : 0));
}

/** A number cell; NaN for empty / non-numeric text. */
export function parseNumber(s: string): number {
  if (s === "" || s.length > 40) return NaN;
  const c = s.charCodeAt(0);
  // Fast reject of text that cannot be a number (Number("  ") = 0, Number("0x10") = 16).
  if (!((c >= 48 && c <= 57) || c === 45 || c === 43 || c === 46)) return NaN;
  if (s.length > 1 && s[1] === "x") return NaN;
  return Number(s);
}

const pad = (n: number) => (n < 10 ? `0${n}` : String(n));

export type TimeUnit = "second" | "minute" | "hour" | "day" | "week" | "month" | "year";

/** A wall-clock time for tooltips, as precise as `unit` says (`second` drops `:00`). */
export function formatTime(ms: number, unit: TimeUnit | "auto" = "auto"): string {
  if (!Number.isFinite(ms)) return "";
  const d = new Date(ms);
  const date = `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}`;
  switch (unit) {
    case "year":
      return String(d.getUTCFullYear());
    case "month":
      return date.slice(0, 7);
    case "week":
      return tr("chart.weekDate", { date });
    case "day":
      return date;
    case "hour":
    case "minute":
      return `${date} ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}`;
    default: {
      const h = d.getUTCHours();
      const mi = d.getUTCMinutes();
      const s = d.getUTCSeconds();
      const msPart = d.getUTCMilliseconds();
      if (unit === "auto" && h === 0 && mi === 0 && s === 0 && msPart === 0) return date;
      const base = `${date} ${pad(h)}:${pad(mi)}:${pad(s)}`;
      return msPart ? `${base}.${String(msPart).padStart(3, "0")}` : base;
    }
  }
}

// ---- Numbers ----------------------------------------------------------------------------------

/** How a column's numbers are shown: fixed decimals (DECIMAL(p,s), integers) or up to `max`. */
export interface NumFormat {
  /** Exactly this many decimals; null = up to `max`, trailing zeros dropped. */
  decimals: number | null;
  max: number;
}

const formatters = new Map<string, Intl.NumberFormat>();
function nf(min: number, max: number): Intl.NumberFormat {
  const key = `${min}/${max}`;
  let f = formatters.get(key);
  if (!f) {
    f = new Intl.NumberFormat("en-US", { minimumFractionDigits: min, maximumFractionDigits: max });
    formatters.set(key, f);
  }
  return f;
}

/** Full value for tooltips: thousands separators and the column's decimals. */
export function formatNumber(v: number, fmt: NumFormat = { decimals: null, max: 4 }): string {
  if (!Number.isFinite(v)) return String(v);
  if (fmt.decimals !== null) return nf(fmt.decimals, fmt.decimals).format(v);
  const abs = Math.abs(v);
  const max = abs >= 1000 ? Math.min(2, fmt.max) : fmt.max;
  return nf(0, max).format(v);
}

/** Big-number units for axis ticks, from the dictionary: `scale:suffix:minMax:minStep`, biggest first. */
function tickUnits(): { scale: number; suffix: string; minMax: number; minStep: number }[] {
  return tr("chart.tickUnits")
    .split(",")
    .map((u) => {
      const [scale, suffix, minMax, minStep] = u.split(":");
      return { scale: Number(scale), suffix, minMax: Number(minMax), minStep: Number(minStep) };
    });
}

/** Month tick label (`03月` / `Mar`). */
function monthTick(m: number): string {
  return tr("chart.monthTicks").split(",")[m] ?? String(m + 1);
}

/** Axis label for a tick: decimals from the step; big axes use the language’s units (tickUnits). */
export function formatTick(v: number, step: number, maxAbs: number): string {
  if (v === 0) return "0";
  for (const u of tickUnits()) {
    if (maxAbs >= u.minMax && Math.abs(step) >= u.minStep) return `${trim(v / u.scale, step / u.scale)}${u.suffix}`;
  }
  const dec = Math.max(0, Math.min(10, -Math.floor(Math.log10(Math.abs(step)) + 1e-9)));
  return nf(dec, dec).format(v);
}

function trim(v: number, step: number): string {
  const dec = Math.max(0, Math.min(6, -Math.floor(Math.log10(Math.abs(step)) + 1e-9)));
  return nf(0, dec).format(v);
}

/** Short label for a log tick (powers of ten). */
export function formatLogTick(v: number): string {
  for (const u of tickUnits()) {
    if (v >= u.scale) return `${nf(0, 2).format(v / u.scale)}${u.suffix}`;
  }
  return nf(0, 10).format(v);
}

// ---- Ticks ------------------------------------------------------------------------------------

/** About `count` round ticks covering [min, max]. */
export function niceTicks(min: number, max: number, count: number): { ticks: number[]; step: number } {
  if (!(max > min)) {
    const v = Number.isFinite(min) ? min : 0;
    const step = v === 0 ? 1 : 10 ** Math.floor(Math.log10(Math.abs(v)));
    return { ticks: [v], step };
  }
  const raw = (max - min) / Math.max(1, count);
  const mag = 10 ** Math.floor(Math.log10(raw));
  const norm = raw / mag;
  const step = (norm >= 5 ? 10 : norm >= 2 ? 5 : norm >= 1.5 ? 2 : norm >= 1 ? 1 : 1) * mag;
  const ticks: number[] = [];
  const first = Math.ceil(min / step - 1e-9) * step;
  for (let t = first; t <= max + step * 1e-9; t += step) ticks.push(Math.abs(t) < step * 1e-9 ? 0 : t);
  return { ticks, step };
}

/** Rounds a domain out to the nice step (axes end on a labelled value). */
export function niceDomain(min: number, max: number, count: number): [number, number] {
  if (!(max > min)) {
    if (!Number.isFinite(min)) return [0, 1];
    if (min === 0) return [0, 1];
    const pad = Math.abs(min) * 0.1;
    return [min - pad, max + pad];
  }
  const { step } = niceTicks(min, max, count);
  return [Math.floor(min / step + 1e-9) * step, Math.ceil(max / step - 1e-9) * step];
}

export function logTicks(min: number, max: number): number[] {
  const lo = Math.floor(Math.log10(min));
  const hi = Math.ceil(Math.log10(max));
  const out: number[] = [];
  const every = Math.max(1, Math.ceil((hi - lo) / 8));
  for (let e = lo; e <= hi; e += every) out.push(10 ** e);
  return out;
}

const TIME_STEPS: [number, TimeUnit, number][] = [
  [1000, "second", 1],
  [5000, "second", 5],
  [15000, "second", 15],
  [30000, "second", 30],
  [MINUTE, "minute", 1],
  [5 * MINUTE, "minute", 5],
  [15 * MINUTE, "minute", 15],
  [30 * MINUTE, "minute", 30],
  [HOUR, "hour", 1],
  [3 * HOUR, "hour", 3],
  [6 * HOUR, "hour", 6],
  [12 * HOUR, "hour", 12],
  [DAY, "day", 1],
  [2 * DAY, "day", 2],
  [WEEK, "week", 1],
  [2 * WEEK, "week", 2],
  [30 * DAY, "month", 1],
  [91 * DAY, "month", 3],
  [182 * DAY, "month", 6],
  [365 * DAY, "year", 1],
];

/** Calendar-aligned ticks for a wall-clock range, with their labels. */
export function timeTicks(min: number, max: number, count: number): { at: number; label: string }[] {
  const span = Math.max(1, max - min);
  const want = span / Math.max(1, count);
  let pick = TIME_STEPS.find(([ms]) => ms >= want);
  let yearStep = 1;
  if (!pick) {
    pick = TIME_STEPS[TIME_STEPS.length - 1];
    const years = want / (365 * DAY);
    const mag = 10 ** Math.floor(Math.log10(years));
    yearStep = [1, 2, 5, 10].map((m) => m * mag).find((s) => s >= years) ?? 10 * mag;
  }
  const [stepMs, unit, n] = pick;
  const out: { at: number; label: string }[] = [];
  const d = new Date(min);
  if (unit === "month" || unit === "year") {
    let y = d.getUTCFullYear();
    let mo = unit === "year" ? 0 : Math.floor(d.getUTCMonth() / n) * n;
    if (unit === "year") y = Math.floor(y / yearStep) * yearStep;
    for (let guard = 0; guard < 1000; guard++) {
      const at = Date.UTC(y, mo, 1);
      if (at > max) break;
      if (at >= min) {
        const dt = new Date(at);
        out.push({ at, label: unit === "year" || dt.getUTCMonth() === 0 ? String(dt.getUTCFullYear()) : monthTick(dt.getUTCMonth()) });
      }
      if (unit === "year") y += yearStep;
      else {
        mo += n;
        if (mo >= 12) {
          mo -= 12;
          y += 1;
        }
      }
    }
    return out;
  }
  let start: number;
  if (unit === "week") {
    // Mondays.
    const day = Math.floor(min / DAY) * DAY;
    const dow = (new Date(day).getUTCDay() + 6) % 7;
    start = day - dow * DAY;
    if (start < min) start += WEEK;
  } else {
    start = Math.ceil(min / stepMs) * stepMs;
  }
  let prevDay = Number.NaN;
  for (let at = start; at <= max && out.length < 1000; at += stepMs) {
    const dt = new Date(at);
    const dayNo = Math.floor(at / DAY);
    let label: string;
    if (unit === "day" || unit === "week") label = `${pad(dt.getUTCMonth() + 1)}-${pad(dt.getUTCDate())}`;
    else if (unit === "second") label = `${pad(dt.getUTCHours())}:${pad(dt.getUTCMinutes())}:${pad(dt.getUTCSeconds())}`;
    else if (dayNo !== prevDay && (dt.getUTCHours() === 0 && dt.getUTCMinutes() === 0)) label = `${pad(dt.getUTCMonth() + 1)}-${pad(dt.getUTCDate())}`;
    else label = `${pad(dt.getUTCHours())}:${pad(dt.getUTCMinutes())}`;
    prevDay = dayNo;
    out.push({ at, label });
  }
  return out;
}
