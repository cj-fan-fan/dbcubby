// Drawing a built chart. One routine draws through a small `Painter`, so the screen (canvas),
// the PNG export (canvas at 2×) and the SVG export are the same picture.
import { type Built, lowerBound, rawValue, type Series } from "@/lib/chart/data";
import { formatLogTick, formatTick, logTicks, niceDomain, niceTicks, timeTicks } from "@/lib/chart/format";
import { tr } from "@/i18n";
import { sans } from "@/lib/fonts";

export const FONT = sans('-apple-system, BlinkMacSystemFont, "SF Pro Text", "PingFang SC", "Helvetica Neue", sans-serif');

export interface ChartTheme {
  bg: string;
  text: string;
  muted: string;
  grid: string;
  axis: string;
  palette: string[];
  other: string;
  crosshair: string;
  selection: string;
}

// Categorical slots in a fixed order, stepped separately for each surface (validated for colour
// vision deficiency on adjacent pairs; the dataviz reference palette).
export const LIGHT: ChartTheme = {
  bg: "#ffffff",
  text: "#1d1d1f",
  muted: "#6e6e73",
  grid: "rgba(0,0,0,0.07)",
  axis: "rgba(0,0,0,0.22)",
  palette: ["#257de0", "#f47230", "#00b894", "#f2a600", "#ee7fac", "#008a17", "#6a4ce2", "#ec4647"],
  other: "#a2a2a8",
  crosshair: "rgba(0,0,0,0.28)",
  selection: "rgba(0,122,255,0.12)",
};

export const DARK: ChartTheme = {
  bg: "#1d1d1f",
  text: "#e6e6e9",
  muted: "#9a9aa1",
  grid: "rgba(255,255,255,0.08)",
  axis: "rgba(255,255,255,0.24)",
  palette: ["#338ced", "#e76624", "#00a888", "#d28e05", "#e24d8b", "#0aac23", "#9887ef", "#eb6263"],
  other: "#6b6b72",
  crosshair: "rgba(255,255,255,0.32)",
  selection: "rgba(10,132,255,0.2)",
};

export function seriesColor(theme: ChartTheme, s: Pick<Series, "color">): string {
  return s.color < 0 ? theme.other : theme.palette[s.color % theme.palette.length];
}

type Align = "left" | "center" | "right";
type Baseline = "top" | "middle" | "bottom";

export interface Painter {
  measure(text: string, size: number): number;
  rect(x: number, y: number, w: number, h: number, fill: string, radius?: number, roundEnd?: "top" | "bottom" | "left" | "right" | "all"): void;
  /** Polyline through (xs[i], ys[i]); NaN breaks it. */
  polyline(xs: ArrayLike<number>, ys: ArrayLike<number>, n: number, stroke: string, width: number): void;
  /** Closed shape: top edge left→right, then bottom edge right→left. */
  band(xs: ArrayLike<number>, top: ArrayLike<number>, bottom: ArrayLike<number>, n: number, fill: string): void;
  dots(xs: ArrayLike<number>, ys: ArrayLike<number>, n: number, r: number, fill: string, ring?: string): void;
  line(x1: number, y1: number, x2: number, y2: number, stroke: string, width?: number): void;
  text(x: number, y: number, s: string, color: string, size: number, align: Align, baseline: Baseline, bold?: boolean): void;
  /** Donut slice from angle a0 to a1 (radians, clockwise from 12 o'clock). */
  slice(cx: number, cy: number, r0: number, r1: number, a0: number, a1: number, fill: string, gap: string): void;
  clip(x: number, y: number, w: number, h: number): void;
  unclip(): void;
}

// ---- Canvas ------------------------------------------------------------------------------------

export class CanvasPainter implements Painter {
  constructor(private ctx: CanvasRenderingContext2D) {}
  private font(size: number, bold = false) {
    this.ctx.font = `${bold ? "600 " : ""}${size}px ${FONT}`;
  }
  measure(text: string, size: number) {
    this.font(size);
    return this.ctx.measureText(text).width;
  }
  rect(x: number, y: number, w: number, h: number, fill: string, radius = 0, roundEnd: "top" | "bottom" | "left" | "right" | "all" = "all") {
    const c = this.ctx;
    c.fillStyle = fill;
    const r = Math.min(radius, Math.abs(w) / 2, Math.abs(h) / 2);
    if (r <= 0.5) {
      c.fillRect(x, y, w, h);
      return;
    }
    const radii =
      roundEnd === "top" ? [r, r, 0, 0] : roundEnd === "bottom" ? [0, 0, r, r] : roundEnd === "right" ? [0, r, r, 0] : roundEnd === "left" ? [r, 0, 0, r] : [r, r, r, r];
    c.beginPath();
    roundRectPath(c, x, y, w, h, radii);
    c.fill();
  }
  polyline(xs: ArrayLike<number>, ys: ArrayLike<number>, n: number, stroke: string, width: number) {
    const c = this.ctx;
    c.strokeStyle = stroke;
    c.lineWidth = width;
    c.lineJoin = "round";
    c.lineCap = "round";
    c.beginPath();
    let pen = false;
    for (let i = 0; i < n; i++) {
      const x = xs[i];
      const y = ys[i];
      if (Number.isNaN(y) || Number.isNaN(x)) {
        pen = false;
        continue;
      }
      if (pen) c.lineTo(x, y);
      else c.moveTo(x, y);
      pen = true;
    }
    c.stroke();
  }
  band(xs: ArrayLike<number>, top: ArrayLike<number>, bottom: ArrayLike<number>, n: number, fill: string) {
    const c = this.ctx;
    c.fillStyle = fill;
    c.beginPath();
    let started = false;
    for (let i = 0; i < n; i++) {
      if (Number.isNaN(top[i])) continue;
      if (started) c.lineTo(xs[i], top[i]);
      else c.moveTo(xs[i], top[i]);
      started = true;
    }
    for (let i = n - 1; i >= 0; i--) if (!Number.isNaN(top[i])) c.lineTo(xs[i], bottom[i]);
    c.closePath();
    c.fill();
  }
  dots(xs: ArrayLike<number>, ys: ArrayLike<number>, n: number, r: number, fill: string, ring?: string) {
    const c = this.ctx;
    c.fillStyle = fill;
    if (n > 3000 && !ring) {
      const d = r * 1.6;
      for (let i = 0; i < n; i++) if (!Number.isNaN(ys[i])) c.fillRect(xs[i] - d / 2, ys[i] - d / 2, d, d);
      return;
    }
    c.beginPath();
    for (let i = 0; i < n; i++) {
      if (Number.isNaN(ys[i])) continue;
      c.moveTo(xs[i] + r, ys[i]);
      c.arc(xs[i], ys[i], r, 0, Math.PI * 2);
    }
    if (ring) {
      c.strokeStyle = ring;
      c.lineWidth = 2;
      c.stroke();
    }
    c.fill();
  }
  line(x1: number, y1: number, x2: number, y2: number, stroke: string, width = 1) {
    const c = this.ctx;
    c.strokeStyle = stroke;
    c.lineWidth = width;
    c.beginPath();
    c.moveTo(x1, y1);
    c.lineTo(x2, y2);
    c.stroke();
  }
  text(x: number, y: number, s: string, color: string, size: number, align: Align, baseline: Baseline, bold = false) {
    const c = this.ctx;
    this.font(size, bold);
    c.fillStyle = color;
    c.textAlign = align;
    c.textBaseline = baseline;
    c.fillText(s, x, y);
  }
  slice(cx: number, cy: number, r0: number, r1: number, a0: number, a1: number, fill: string, gap: string) {
    const c = this.ctx;
    const s = a0 - Math.PI / 2;
    const e = a1 - Math.PI / 2;
    c.beginPath();
    c.arc(cx, cy, r1, s, e);
    c.arc(cx, cy, r0, e, s, true);
    c.closePath();
    c.fillStyle = fill;
    c.fill();
    c.strokeStyle = gap;
    c.lineWidth = 2;
    c.stroke();
  }
  clip(x: number, y: number, w: number, h: number) {
    this.ctx.save();
    this.ctx.beginPath();
    this.ctx.rect(x, y, w, h);
    this.ctx.clip();
  }
  unclip() {
    this.ctx.restore();
  }
}

function roundRectPath(c: CanvasRenderingContext2D, x: number, y: number, w: number, h: number, [tl, tr, br, bl]: number[]) {
  if (w < 0) {
    x += w;
    w = -w;
  }
  if (h < 0) {
    y += h;
    h = -h;
  }
  c.moveTo(x + tl, y);
  c.lineTo(x + w - tr, y);
  c.quadraticCurveTo(x + w, y, x + w, y + tr);
  c.lineTo(x + w, y + h - br);
  c.quadraticCurveTo(x + w, y + h, x + w - br, y + h);
  c.lineTo(x + bl, y + h);
  c.quadraticCurveTo(x, y + h, x, y + h - bl);
  c.lineTo(x, y + tl);
  c.quadraticCurveTo(x, y, x + tl, y);
  c.closePath();
}

// ---- SVG ---------------------------------------------------------------------------------------

const esc = (s: string) => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
const f = (n: number) => (Math.round(n * 10) / 10).toString();

export class SvgPainter implements Painter {
  private out: string[] = [];
  private clips = 0;
  private open = 0;
  private measurer: CanvasRenderingContext2D | null;
  constructor() {
    this.measurer = document.createElement("canvas").getContext("2d");
  }
  measure(text: string, size: number) {
    if (!this.measurer) return text.length * size * 0.6;
    this.measurer.font = `${size}px ${FONT}`;
    return this.measurer.measureText(text).width;
  }
  rect(x: number, y: number, w: number, h: number, fill: string, radius = 0, roundEnd: "top" | "bottom" | "left" | "right" | "all" = "all") {
    if (w < 0) {
      x += w;
      w = -w;
    }
    if (h < 0) {
      y += h;
      h = -h;
    }
    const r = Math.min(radius, w / 2, h / 2);
    if (r <= 0.5 || roundEnd === "all") {
      this.out.push(`<rect x="${f(x)}" y="${f(y)}" width="${f(w)}" height="${f(h)}"${r > 0.5 ? ` rx="${f(r)}"` : ""} fill="${fill}"/>`);
      return;
    }
    const [tl, tr, br, bl] = roundEnd === "top" ? [r, r, 0, 0] : roundEnd === "bottom" ? [0, 0, r, r] : roundEnd === "right" ? [0, r, r, 0] : [r, 0, 0, r];
    const d = `M${f(x + tl)} ${f(y)}H${f(x + w - tr)}Q${f(x + w)} ${f(y)} ${f(x + w)} ${f(y + tr)}V${f(y + h - br)}Q${f(x + w)} ${f(y + h)} ${f(x + w - br)} ${f(y + h)}H${f(x + bl)}Q${f(x)} ${f(y + h)} ${f(x)} ${f(y + h - bl)}V${f(y + tl)}Q${f(x)} ${f(y)} ${f(x + tl)} ${f(y)}Z`;
    this.out.push(`<path d="${d}" fill="${fill}"/>`);
  }
  polyline(xs: ArrayLike<number>, ys: ArrayLike<number>, n: number, stroke: string, width: number) {
    const parts: string[] = [];
    let pen = false;
    for (let i = 0; i < n; i++) {
      if (Number.isNaN(ys[i]) || Number.isNaN(xs[i])) {
        pen = false;
        continue;
      }
      parts.push(`${pen ? "L" : "M"}${f(xs[i])} ${f(ys[i])}`);
      pen = true;
    }
    if (parts.length) this.out.push(`<path d="${parts.join("")}" fill="none" stroke="${stroke}" stroke-width="${width}" stroke-linejoin="round" stroke-linecap="round"/>`);
  }
  band(xs: ArrayLike<number>, top: ArrayLike<number>, bottom: ArrayLike<number>, n: number, fill: string) {
    const parts: string[] = [];
    for (let i = 0; i < n; i++) if (!Number.isNaN(top[i])) parts.push(`${parts.length ? "L" : "M"}${f(xs[i])} ${f(top[i])}`);
    for (let i = n - 1; i >= 0; i--) if (!Number.isNaN(top[i])) parts.push(`L${f(xs[i])} ${f(bottom[i])}`);
    if (parts.length) this.out.push(`<path d="${parts.join("")}Z" fill="${fill}"/>`);
  }
  dots(xs: ArrayLike<number>, ys: ArrayLike<number>, n: number, r: number, fill: string, ring?: string) {
    const parts: string[] = [];
    for (let i = 0; i < n; i++) {
      if (Number.isNaN(ys[i])) continue;
      parts.push(`<circle cx="${f(xs[i])}" cy="${f(ys[i])}" r="${r}"/>`);
    }
    this.out.push(`<g fill="${fill}"${ring ? ` stroke="${ring}" stroke-width="2"` : ""}>${parts.join("")}</g>`);
  }
  line(x1: number, y1: number, x2: number, y2: number, stroke: string, width = 1) {
    this.out.push(`<line x1="${f(x1)}" y1="${f(y1)}" x2="${f(x2)}" y2="${f(y2)}" stroke="${stroke}" stroke-width="${width}"/>`);
  }
  text(x: number, y: number, s: string, color: string, size: number, align: Align, baseline: Baseline, bold = false) {
    const anchor = align === "left" ? "start" : align === "right" ? "end" : "middle";
    const dy = baseline === "top" ? size * 0.8 : baseline === "middle" ? size * 0.35 : -size * 0.2;
    this.out.push(
      `<text x="${f(x)}" y="${f(y + dy)}" fill="${color}" font-size="${size}"${bold ? ' font-weight="600"' : ""} text-anchor="${anchor}">${esc(s)}</text>`,
    );
  }
  slice(cx: number, cy: number, r0: number, r1: number, a0: number, a1: number, fill: string, gap: string) {
    const pt = (r: number, a: number) => `${f(cx + r * Math.sin(a))} ${f(cy - r * Math.cos(a))}`;
    const large = a1 - a0 > Math.PI ? 1 : 0;
    if (a1 - a0 >= Math.PI * 2 - 1e-6) {
      // Full ring: two halves.
      this.slice(cx, cy, r0, r1, a0, a0 + Math.PI, fill, gap);
      this.slice(cx, cy, r0, r1, a0 + Math.PI, a1, fill, gap);
      return;
    }
    const d = `M${pt(r1, a0)}A${f(r1)} ${f(r1)} 0 ${large} 1 ${pt(r1, a1)}L${pt(r0, a1)}A${f(r0)} ${f(r0)} 0 ${large} 0 ${pt(r0, a0)}Z`;
    this.out.push(`<path d="${d}" fill="${fill}" stroke="${gap}" stroke-width="2"/>`);
  }
  clip(x: number, y: number, w: number, h: number) {
    const id = `c${++this.clips}`;
    this.out.push(`<clipPath id="${id}"><rect x="${f(x)}" y="${f(y)}" width="${f(w)}" height="${f(h)}"/></clipPath><g clip-path="url(#${id})">`);
    this.open++;
  }
  unclip() {
    if (this.open > 0) {
      this.out.push("</g>");
      this.open--;
    }
  }
  document(w: number, h: number, background: string | null): string {
    const bg = background ? `<rect width="${w}" height="${h}" fill="${background}"/>` : "";
    return `<?xml version="1.0" encoding="UTF-8"?>\n<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}" font-family="${esc(FONT)}">${bg}${this.out.join("")}</svg>\n`;
  }
}

// ---- Layout and drawing ------------------------------------------------------------------------

export interface Frame {
  plot: { x: number; y: number; w: number; h: number };
  /** Horizontal bars: categories go down the Y axis. */
  horizontal: boolean;
  /** X value → pixel (continuous axes; category index for slots). */
  px: (x: number) => number;
  /** Pixel → X value. */
  xAt: (px: number) => number;
  /** Value → pixel along the value axis. */
  py: (v: number) => number;
  xDomain: [number, number];
  /** Category slots: width of a slot and where each visible series' bar sits in it. */
  slot?: { size: number; bars: { key: string; offset: number; width: number }[] };
  pie?: { cx: number; cy: number; r0: number; r1: number; angles: { a0: number; a1: number; i: number }[] };
}

const AXIS_FONT = 11;
const PAD = 12;

export interface DrawOptions {
  w: number;
  h: number;
  theme: ChartTheme;
  /** Zoomed X range (continuous axes). */
  domain: [number, number] | null;
  hidden: Set<string>;
  /** Exports: legend drawn into the picture. */
  legend?: boolean;
  /** Exports: a title line. */
  title?: string;
}

function visibleOf(series: Series[], hidden: Set<string>) {
  return series.filter((s) => !hidden.has(s.key));
}

/** Draws the chart; returns the frame used for hover and zoom. */
export function drawChart(p: Painter, b: Built, series: Series[], o: DrawOptions): Frame {
  const { theme } = o;
  let top = PAD - 4;
  if (o.title) {
    p.text(PAD, top, o.title, theme.text, 13, "left", "top", true);
    top += 22;
  }
  if (o.legend) top = drawLegend(p, b, o, top);
  const vis = visibleOf(series, o.hidden);
  if (b.spec.type === "pie") return drawPie(p, b, o, top);

  const horizontal = b.spec.type === "hbar";
  const slots = b.xRole === "category";
  const nCat = b.categories?.length ?? 0;

  // Value domain over what is visible.
  let lo = Infinity;
  let hi = -Infinity;
  const [dx0, dx1] = o.domain ?? [-Infinity, Infinity];
  for (const s of vis) {
    const from = o.domain && !slots ? Math.max(0, lowerBound(s.xs, dx0) - 1) : 0;
    const to = o.domain && !slots ? Math.min(s.xs.length, lowerBound(s.xs, dx1) + 1) : s.xs.length;
    for (let i = from; i < to; i++) {
      const v = s.ys[i];
      if (Number.isNaN(v) || (b.spec.yLog && v <= 0)) continue;
      if (v < lo) lo = v;
      if (v > hi) hi = v;
      if (s.base) {
        const bv = s.base[i];
        if (!Number.isNaN(bv) && !(b.spec.yLog && bv <= 0)) {
          if (bv < lo) lo = bv;
          if (bv > hi) hi = bv;
        }
      }
    }
  }
  if (!Number.isFinite(lo)) {
    lo = b.spec.yLog ? 1 : 0;
    hi = b.spec.yLog ? 10 : 1;
  }
  const isBar = b.spec.type === "bar" || b.spec.type === "hbar";
  const log = b.spec.yLog;
  if (!log && (isBar || b.spec.yZero || b.spec.type === "area")) {
    lo = Math.min(lo, 0);
    hi = Math.max(hi, 0);
  }
  let vTicks: { at: number; label: string }[];
  let v0: number;
  let v1: number;
  const valueLen = horizontal ? o.w : o.h;
  const tickCount = Math.max(2, Math.round(valueLen / (horizontal ? 90 : 50)));
  if (log) {
    v0 = 10 ** Math.floor(Math.log10(lo));
    v1 = 10 ** Math.ceil(Math.log10(hi));
    if (v1 <= v0) v1 = v0 * 10;
    vTicks = logTicks(v0, v1).map((t) => ({ at: t, label: formatLogTick(t) }));
  } else {
    [v0, v1] = niceDomain(lo, hi, tickCount);
    const { ticks, step } = niceTicks(v0, v1, tickCount);
    const maxAbs = Math.max(Math.abs(v0), Math.abs(v1));
    vTicks = ticks.map((t) => ({ at: t, label: formatTick(t, step, maxAbs) }));
  }

  // Margins: value labels on the left (or category labels for horizontal bars).
  let left: number;
  if (horizontal) {
    let w = 0;
    for (const c of b.categories ?? []) w = Math.max(w, p.measure(c, AXIS_FONT));
    left = Math.min(Math.max(40, w + 14), Math.max(60, o.w * 0.3));
  } else {
    let w = 0;
    for (const t of vTicks) w = Math.max(w, p.measure(t.label, AXIS_FONT));
    left = w + 10;
  }
  const plot = { x: PAD + left, y: top + 6, w: Math.max(10, o.w - PAD * 2 - left - 6), h: Math.max(10, o.h - top - 6 - 22 - PAD / 2) };

  const vScale = (v: number) => {
    const t = log ? (Math.log10(v) - Math.log10(v0)) / (Math.log10(v1) - Math.log10(v0)) : (v - v0) / (v1 - v0);
    return horizontal ? plot.x + t * plot.w : plot.y + plot.h - t * plot.h;
  };

  // X: continuous domain, or category slots.
  let xDomain: [number, number];
  if (slots) xDomain = [-0.5, nCat - 0.5];
  else if (o.domain) xDomain = o.domain;
  else {
    let a = Infinity;
    let z = -Infinity;
    for (const s of vis.length ? vis : series) {
      if (s.xs.length === 0) continue;
      a = Math.min(a, s.xs[0]);
      z = Math.max(z, s.xs[s.xs.length - 1]);
    }
    if (!Number.isFinite(a)) [a, z] = [0, 1];
    if (a === z) {
      const pad = b.xRole === "time" ? 3_600_000 : Math.abs(a) * 0.1 || 1;
      [a, z] = [a - pad, z + pad];
    }
    if (b.xRole === "number" && b.spec.type === "scatter") [a, z] = niceDomain(a, z, Math.max(2, Math.round(plot.w / 90)));
    xDomain = [a, z];
  }
  // A centred tick label at the edge moves in rather than being cut off.
  const inside = (at: number, w: number) => Math.min(Math.max(at, w / 2 + 2), o.w - w / 2 - 2);
  const span = xDomain[1] - xDomain[0] || 1;
  const catLen = horizontal ? plot.h : plot.w;
  const catStart = horizontal ? plot.y : plot.x;
  const px = (x: number) => catStart + ((x - xDomain[0]) / span) * catLen;
  const xAt = (pix: number) => xDomain[0] + ((pix - catStart) / catLen) * span;

  // Grid and value axis.
  for (const t of vTicks) {
    if (t.at < v0 - 1e-9 || t.at > v1 + 1e-9) continue;
    const pos = Math.round(vScale(t.at)) + 0.5;
    if (horizontal) {
      p.line(pos, plot.y, pos, plot.y + plot.h, theme.grid);
      p.text(inside(pos, p.measure(t.label, AXIS_FONT)), plot.y + plot.h + 6, t.label, theme.muted, AXIS_FONT, "center", "top");
    } else {
      p.line(plot.x, pos, plot.x + plot.w, pos, theme.grid);
      p.text(plot.x - 8, pos, t.label, theme.muted, AXIS_FONT, "right", "middle");
    }
  }

  // Category / X axis labels.
  if (slots) {
    const slotPx = catLen / Math.max(1, nCat);
    const minGap = horizontal ? AXIS_FONT + 4 : 0;
    let every = 1;
    if (horizontal) every = Math.max(1, Math.ceil(minGap / slotPx));
    else {
      let widest = 0;
      for (const c of b.categories ?? []) widest = Math.max(widest, Math.min(120, p.measure(c, AXIS_FONT)));
      every = Math.max(1, Math.ceil((widest + 10) / slotPx));
    }
    for (let i = 0; i < nCat; i += every) {
      const label = b.categories![i];
      const at = px(i);
      if (horizontal) p.text(plot.x - 8, at, ellipsis(p, label, left - 10), theme.muted, AXIS_FONT, "right", "middle");
      else p.text(at, plot.y + plot.h + 6, ellipsis(p, label, Math.max(30, slotPx * every - 8)), theme.muted, AXIS_FONT, "center", "top");
    }
  } else {
    const count = Math.max(2, Math.round(plot.w / 100));
    const ticks =
      b.xRole === "time"
        ? timeTicks(xDomain[0], xDomain[1], count)
        : (() => {
            const { ticks: t, step } = niceTicks(xDomain[0], xDomain[1], count);
            const maxAbs = Math.max(Math.abs(xDomain[0]), Math.abs(xDomain[1]));
            return t.map((v) => ({ at: v, label: formatTick(v, step, maxAbs) }));
          })();
    let lastRight = -Infinity;
    for (const t of ticks) {
      const at = px(t.at);
      if (at < plot.x - 1 || at > plot.x + plot.w + 1) continue;
      const w = p.measure(t.label, AXIS_FONT);
      if (at - w / 2 < lastRight + 8) continue;
      lastRight = at + w / 2;
      if (b.spec.type === "scatter") p.line(Math.round(at) + 0.5, plot.y, Math.round(at) + 0.5, plot.y + plot.h, theme.grid);
      p.line(Math.round(at) + 0.5, plot.y + plot.h, Math.round(at) + 0.5, plot.y + plot.h + 4, theme.axis);
      p.text(inside(at, w), plot.y + plot.h + 6, t.label, theme.muted, AXIS_FONT, "center", "top");
    }
  }
  // Baseline.
  const zero = !log && v0 <= 0 && v1 >= 0 ? vScale(0) : log ? vScale(v0) : horizontal ? plot.x : plot.y + plot.h;
  if (horizontal) p.line(Math.round(zero) + 0.5, plot.y, Math.round(zero) + 0.5, plot.y + plot.h, theme.axis);
  else p.line(plot.x, Math.round(zero) + 0.5, plot.x + plot.w, Math.round(zero) + 0.5, theme.axis);

  const frame: Frame = { plot, horizontal, px, xAt, py: vScale, xDomain };
  p.clip(plot.x - 4, plot.y - 4, plot.w + 8, plot.h + 8);
  const clampV = (v: number) => (log ? (v <= 0 ? NaN : vScale(v)) : vScale(v));

  if (isBar) {
    const slotPx = catLen / Math.max(1, nCat);
    const stacked = b.spec.stacked;
    const groupW = slotPx * (stacked ? 0.62 : 0.78);
    const nb = stacked ? 1 : Math.max(1, vis.length);
    const gap = nb > 1 && groupW / nb > 6 ? 2 : 0;
    const barW = Math.max(1, (groupW - gap * (nb - 1)) / nb);
    frame.slot = {
      size: slotPx,
      bars: vis.map((s, k) => ({ key: s.key, offset: stacked ? -groupW / 2 : -groupW / 2 + k * (barW + gap), width: barW })),
    };
    vis.forEach((s, k) => {
      const color = seriesColor(theme, s);
      const off = frame.slot!.bars[k].offset;
      for (let i = 0; i < s.ys.length; i++) {
        const v = s.ys[i];
        if (Number.isNaN(v)) continue;
        const base = s.base ? s.base[i] : log ? v0 : 0;
        const a = clampV(base) || zero;
        const z = clampV(v);
        if (Number.isNaN(z)) continue;
        const c = px(i) + off;
        const positive = v >= (s.base ? s.base[i] : 0);
        // A 1px surface gap between stacked segments.
        const inset = s.base && Math.abs(z - a) > 3 ? 1 : 0;
        if (horizontal) {
          const x0 = Math.min(a, z) + (positive ? inset : 0);
          const w = Math.max(1, Math.abs(z - a) - inset);
          p.rect(x0, c, w, barW, color, Math.min(4, barW / 2), positive ? "right" : "left");
        } else {
          const y0 = Math.min(a, z) + (positive ? 0 : inset);
          const h = Math.max(1, Math.abs(z - a) - inset);
          p.rect(c, y0, barW, h, color, Math.min(4, barW / 2), positive ? "top" : "bottom");
        }
      }
    });
  } else {
    for (const s of vis) {
      const color = seriesColor(theme, s);
      const n = s.xs.length;
      const xs = new Float64Array(n);
      const ys = new Float64Array(n);
      for (let i = 0; i < n; i++) {
        xs[i] = px(s.xs[i]);
        ys[i] = clampV(s.ys[i]);
      }
      if (b.spec.type === "scatter") {
        p.dots(xs, ys, n, n > 2000 ? 2 : 3, withAlpha(color, n > 2000 ? 0.55 : 0.8));
        continue;
      }
      if (b.spec.type === "area") {
        const bottom = new Float64Array(n);
        for (let i = 0; i < n; i++) bottom[i] = s.base ? clampV(s.base[i]) : zero;
        p.band(xs, ys, bottom, n, withAlpha(color, s.base ? 0.55 : 0.18));
      }
      p.polyline(xs, ys, n, color, 2);
      if (n <= 40 && plot.w / Math.max(1, n) > 12) p.dots(xs, ys, n, 3, color, theme.bg);
    }
  }
  p.unclip();
  return frame;
}

function drawPie(p: Painter, b: Built, o: DrawOptions, top: number): Frame {
  const { theme } = o;
  const s = b.series[0];
  const values: { v: number; i: number }[] = [];
  let total = 0;
  for (let i = 0; i < s.ys.length; i++) {
    const v = s.ys[i];
    if (!(v > 0) || o.hidden.has(`${s.key}#${i}`)) continue;
    values.push({ v, i });
    total += v;
  }
  const cx = o.w / 2;
  const cy = top + (o.h - top) / 2;
  const r1 = Math.max(10, Math.min(o.w, o.h - top) / 2 - 16);
  const r0 = r1 * 0.58;
  const angles: { a0: number; a1: number; i: number }[] = [];
  let a = 0;
  for (const { v, i } of values) {
    const a1 = a + (v / total) * Math.PI * 2;
    p.slice(cx, cy, r0, r1, a, a1, pieColor(theme, b, i), theme.bg);
    angles.push({ a0: a, a1, i });
    a = a1;
  }
  for (const { a0, a1, i } of angles) {
    const share = (a1 - a0) / (Math.PI * 2);
    if (share < 0.05) continue;
    const mid = (a0 + a1) / 2;
    const rr = (r0 + r1) / 2;
    p.text(cx + rr * Math.sin(mid), cy - rr * Math.cos(mid), `${Math.round(share * 100)}%`, "#ffffff", 11, "center", "middle", true);
    void i;
  }
  if (total > 0) {
    p.text(cx, cy - 8, formatTotal(b, total), theme.text, 15, "center", "middle", true);
    p.text(cx, cy + 11, tr("status.total"), theme.muted, 11, "center", "middle");
  }
  const frame: Frame = {
    plot: { x: 0, y: top, w: o.w, h: o.h - top },
    horizontal: false,
    px: (x) => x,
    xAt: (x) => x,
    py: (v) => v,
    xDomain: [0, 1],
    pie: { cx, cy, r0, r1, angles },
  };
  return frame;
}

function formatTotal(b: Built, v: number): string {
  return new Intl.NumberFormat("en-US", { maximumFractionDigits: b.yFmt.decimals ?? 2 }).format(v);
}

/** Pie slices take the categorical slots in order; the folded "other" slice is gray. */
export function pieColor(theme: ChartTheme, b: Built, i: number): string {
  if (b.otherCategory && b.categories && i === b.categories.length - 1) return theme.other;
  return theme.palette[i % theme.palette.length];
}

/** Legend entries (series, or pie slices). */
export function legendItems(b: Built, theme: ChartTheme): { key: string; name: string; color: string }[] {
  if (b.spec.type === "pie") {
    const s = b.series[0];
    return (b.categories ?? []).map((c, i) => ({ key: `${s.key}#${i}`, name: c, color: pieColor(theme, b, i) })).filter((_, i) => s.ys[i] > 0);
  }
  return b.series.map((s) => ({ key: s.key, name: s.name, color: seriesColor(theme, s) }));
}

function drawLegend(p: Painter, b: Built, o: DrawOptions, top: number): number {
  const items = legendItems(b, o.theme);
  if (items.length < 2 && b.spec.type !== "pie") return top;
  let x = PAD;
  let y = top;
  for (const it of items) {
    const w = 14 + Math.min(180, p.measure(it.name, 11.5)) + 14;
    if (x + w > o.w - PAD && x > PAD) {
      x = PAD;
      y += 18;
    }
    const dim = o.hidden.has(it.key);
    p.rect(x, y + 3, 9, 9, dim ? o.theme.grid : it.color, 2);
    p.text(x + 14, y + 7.5, ellipsis(p, it.name, 180, 11.5), dim ? o.theme.muted : o.theme.text, 11.5, "left", "middle");
    x += w;
  }
  return y + 24;
}

function ellipsis(p: Painter, s: string, max: number, size = AXIS_FONT): string {
  if (p.measure(s, size) <= max) return s;
  let lo = 0;
  let hi = s.length;
  while (lo < hi) {
    const m = (lo + hi + 1) >> 1;
    if (p.measure(`${s.slice(0, m)}…`, size) <= max) lo = m;
    else hi = m - 1;
  }
  return `${s.slice(0, lo)}…`;
}

export function withAlpha(hex: string, a: number): string {
  if (!hex.startsWith("#") || hex.length !== 7) return hex;
  const n = parseInt(hex.slice(1), 16);
  return `rgba(${(n >> 16) & 255},${(n >> 8) & 255},${n & 255},${a})`;
}

// ---- Hover -------------------------------------------------------------------------------------

export interface HoverInfo {
  title: string;
  rows: { key: string; name: string; color: string; value: string }[];
  /** Crosshair X (continuous), slot (category) or slice. */
  x?: number;
  slot?: number;
  sliceIndex?: number;
  points: { x: number; y: number; color: string }[];
  /** Stacked series: the sum of the shown ones. */
  total?: string;
}

/** Sum of the stacked values at one place, for the tooltip. */
function stackTotal(b: Built, values: number[], fmt: (v: number) => string): string | undefined {
  if (!b.spec.stacked || values.length < 2) return undefined;
  let sum = 0;
  let any = false;
  for (const v of values) {
    if (Number.isNaN(v)) continue;
    sum += v;
    any = true;
  }
  return any ? fmt(sum) : undefined;
}

/** What is under the pointer at (mx, my) (canvas CSS pixels). */
export function hoverAt(b: Built, series: Series[], frame: Frame, theme: ChartTheme, hidden: Set<string>, mx: number, my: number, fmt: (v: number) => string): HoverInfo | null {
  const { plot } = frame;
  if (frame.pie) {
    const { cx, cy, r0, r1, angles } = frame.pie;
    const dx = mx - cx;
    const dy = my - cy;
    const r = Math.hypot(dx, dy);
    if (r < r0 - 2 || r > r1 + 2) return null;
    let ang = Math.atan2(dx, -dy);
    if (ang < 0) ang += Math.PI * 2;
    const hit = angles.find((a) => ang >= a.a0 && ang < a.a1);
    if (!hit) return null;
    const total = angles.reduce((n, a) => n + (a.a1 - a.a0), 0);
    const share = (hit.a1 - hit.a0) / total;
    const s = b.series[0];
    return {
      title: b.categories![hit.i],
      rows: [{ key: s.key, name: s.name, color: pieColor(theme, b, hit.i), value: tr("chart.seriesWithShare", { ys: fmt(s.ys[hit.i]), share: (share * 100).toFixed(1) }) }],
      sliceIndex: hit.i,
      points: [],
    };
  }
  if (mx < plot.x - 2 || mx > plot.x + plot.w + 2 || my < plot.y - 2 || my > plot.y + plot.h + 2) return null;
  const vis = series.filter((s) => !hidden.has(s.key));
  if (b.xRole === "category") {
    const along = frame.horizontal ? my : mx;
    const slot = Math.round(frame.xAt(along));
    if (slot < 0 || slot >= (b.categories?.length ?? 0)) return null;
    const rows = vis.map((s) => ({ key: s.key, name: s.name, color: seriesColor(theme, s), value: fmt(rawValue(s, slot)) }));
    const points =
      b.spec.type === "line" || b.spec.type === "area"
        ? vis.filter((s) => !Number.isNaN(s.ys[slot])).map((s) => ({ x: frame.px(slot), y: frame.py(s.ys[slot]), color: seriesColor(theme, s) }))
        : [];
    const total = stackTotal(b, vis.map((s) => rawValue(s, slot)), fmt);
    return { title: b.categories![slot], rows, slot, points, total };
  }
  if (b.spec.type === "scatter") {
    let best = Infinity;
    let hit: { s: Series; i: number } | null = null;
    for (const s of vis) {
      for (let i = 0; i < s.xs.length; i++) {
        const dx = frame.px(s.xs[i]) - mx;
        if (dx > 12 || dx < -12) continue;
        const dy = frame.py(s.ys[i]) - my;
        const d = dx * dx + dy * dy;
        if (d < best) {
          best = d;
          hit = { s, i };
        }
      }
    }
    if (!hit || best > 144) return null;
    const { s, i } = hit;
    return {
      title: tr("chart.nameColonValues", { name: b.xCol.name, xs: b.xLabel(s.xs[i]) }),
      rows: [{ key: s.key, name: s.name, color: seriesColor(theme, s), value: fmt(s.ys[i]) }],
      x: s.xs[i],
      points: [{ x: frame.px(s.xs[i]), y: frame.py(s.ys[i]), color: seriesColor(theme, s) }],
    };
  }
  const x = frame.xAt(mx);
  // The nearest X among the series, then each series' value there.
  let nearest = NaN;
  let bestD = Infinity;
  for (const s of vis) {
    const i = nearestIndex(s.xs, x);
    if (i < 0) continue;
    const d = Math.abs(s.xs[i] - x);
    if (d < bestD) {
      bestD = d;
      nearest = s.xs[i];
    }
  }
  if (Number.isNaN(nearest)) return null;
  const tol = (frame.xDomain[1] - frame.xDomain[0]) / Math.max(1, plot.w) * 6;
  const rows: HoverInfo["rows"] = [];
  const points: HoverInfo["points"] = [];
  const values: number[] = [];
  for (const s of vis) {
    const i = nearestIndex(s.xs, nearest);
    const ok = i >= 0 && Math.abs(s.xs[i] - nearest) <= tol;
    if (ok) values.push(rawValue(s, i));
    rows.push({ key: s.key, name: s.name, color: seriesColor(theme, s), value: ok ? fmt(rawValue(s, i)) : "—" });
    if (ok && !Number.isNaN(s.ys[i])) points.push({ x: frame.px(s.xs[i]), y: frame.py(s.ys[i]), color: seriesColor(theme, s) });
  }
  return { title: b.xLabel(nearest), rows, x: nearest, points, total: stackTotal(b, values, fmt) };
}

function nearestIndex(xs: Float64Array, x: number): number {
  if (xs.length === 0) return -1;
  const i = lowerBound(xs, x);
  if (i <= 0) return 0;
  if (i >= xs.length) return xs.length - 1;
  return x - xs[i - 1] <= xs[i] - x ? i - 1 : i;
}
