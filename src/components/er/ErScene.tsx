// What an ER diagram draws: table boxes, relation lines with crow's-foot ends, schema frames,
// and the minimap. Plain SVG with colours written out (no classes, no CSS variables), so the
// same elements serialize into a standalone SVG / PNG. Boxes and lines are memoized: dragging
// one table re-renders that box and its lines only.
import { memo } from "react";

import {
  BADGE_W,
  BOX_PAD,
  type ErColumn,
  type ErTable,
  fitWidth,
  HEADER_H,
  monoWidth,
  type Relation,
  ROW_H,
  shortType,
  textWidth,
} from "@/lib/er";
import type { Point, Rect } from "@/lib/erLayout";
import { routeMid, routePath } from "@/lib/erRoute";
import { tr } from "@/i18n";
import { mono, sans } from "@/lib/fonts";

export const FONT = sans(`-apple-system, BlinkMacSystemFont, "SF Pro Text", "Helvetica Neue", "PingFang SC", sans-serif`);
export const MONO = mono(`ui-monospace, "SF Mono", SFMono-Regular, Menlo, Monaco, monospace`);

export interface ErPalette {
  canvas: string;
  box: string;
  header: string;
  border: string;
  text: string;
  muted: string;
  type: string;
  faint: string;
  edge: string;
  /** Virtual relations (added in the app). */
  virtual: string;
  hi: string;
  pk: string;
  fk: string;
  uq: string;
  frame: string;
  frameFill: string;
  rowHi: string;
  match: string;
  matchFill: string;
}

export const LIGHT: ErPalette = {
  canvas: "#f6f6f8",
  box: "#ffffff",
  header: "#efeff2",
  border: "#c6c6ce",
  text: "#1d1d1f",
  muted: "#6e6e75",
  type: "#86868d",
  faint: "#b4b4bb",
  edge: "#8a8a93",
  virtual: "#8a4fd6",
  hi: "#007aff",
  pk: "#c27c0e",
  fk: "#007aff",
  uq: "#2f9e5b",
  frame: "#d9d9df",
  frameFill: "rgba(0,0,0,0.02)",
  rowHi: "rgba(0,122,255,0.11)",
  match: "#e0920a",
  matchFill: "#fff5dc",
};

export const DARK: ErPalette = {
  canvas: "#1a1a1c",
  box: "#28282b",
  header: "#323236",
  border: "#4b4b52",
  text: "#e6e6e9",
  muted: "#a0a0a7",
  type: "#8b8b93",
  faint: "#5d5d64",
  edge: "#7a7a83",
  virtual: "#b48cff",
  hi: "#0a84ff",
  pk: "#f0a830",
  fk: "#4ea1ff",
  uq: "#4cc38a",
  frame: "#3b3b41",
  frameFill: "rgba(255,255,255,0.02)",
  rowHi: "rgba(10,132,255,0.24)",
  match: "#f0a830",
  matchFill: "#3d3320",
};

/** A table as drawn: its label, the columns shown and the box size. */
export interface SceneBox {
  id: string;
  table: ErTable;
  /** Drawn in the header: inside a schema frame the schema is left out. */
  label: string;
  /** The name with its schema when the diagram spans several. */
  full: string;
  cols: ErColumn[];
  w: number;
  h: number;
}

export type BoxState = "normal" | "selected" | "near" | "dim";

/** Vertical centre of a column's row (`-1`: the header). */
export function rowY(row: number): number {
  return row < 0 ? HEADER_H / 2 : HEADER_H + 3 + row * ROW_H + ROW_H / 2;
}

function badge(c: ErColumn): { text: string; key: "pk" | "fk" | "uq" } | null {
  if (c.pk) return { text: "PK", key: "pk" };
  if (c.fk) return { text: "FK", key: "fk" };
  if (c.unique) return { text: "UQ", key: "uq" };
  return null;
}

/** What a row shows, cut to the box: name (with `*` when NOT NULL) and type. */
export function rowText(c: ErColumn, w: number): { name: string; type: string; cut: boolean } {
  const room = w - BOX_PAD * 2 - BADGE_W;
  const full = shortType(c.dataType);
  const star = c.nullable ? 0 : 8;
  // The type gets what the name leaves, and at least 45 % of the row when both are long.
  const typeRoom = Math.max(36, room * 0.45, room - textWidth(c.name, 12) - 10 - star);
  const type = fitWidth(full, typeRoom, (s) => monoWidth(s, 10.5));
  const name = fitWidth(c.name, room - monoWidth(type, 10.5) - 10 - star, (s) => textWidth(s, 12));
  return { name, type, cut: name !== c.name || type !== full };
}

export const TableBox = memo(function TableBox({
  box,
  x,
  y,
  state,
  match,
  hiCols,
  lod,
  pal,
}: {
  box: SceneBox;
  x: number;
  y: number;
  state: BoxState;
  match: boolean;
  /** Columns to highlight, joined with "\n" (a string keeps the memo cheap). */
  hiCols: string;
  lod: boolean;
  pal: ErPalette;
}) {
  const { w, h, cols, table } = box;
  const hi = hiCols ? new Set(hiCols.split("\n")) : null;
  const label = fitWidth(box.label, w - BOX_PAD * 2 - 16, (s) => textWidth(s, 12.5, true));
  const stroke = state === "selected" ? pal.hi : match ? pal.match : pal.border;
  const strokeWidth = state === "selected" || match ? 2 : 1;
  return (
    <g data-tid={box.id} transform={`translate(${x},${y})`} opacity={state === "dim" ? 0.25 : undefined} style={{ cursor: "pointer" }}>
      <rect width={w} height={h} rx={6} fill={match ? pal.matchFill : pal.box} />
      <path d={`M0,6a6,6 0 0 1 6,-6H${w - 6}a6,6 0 0 1 6,6V${HEADER_H}H0Z`} fill={match ? pal.matchFill : pal.header} />
      {/* A small table glyph, then the name. */}
      <g fill="none" stroke={table.external ? pal.faint : pal.muted} strokeWidth={1}>
        <rect x={BOX_PAD + 0.5} y={10.5} width={10} height={9} rx={1.5} />
        <path d={`M${BOX_PAD + 0.5},13.5H${BOX_PAD + 10.5}M${BOX_PAD + 4},13.5V19.5`} />
      </g>
      <text x={BOX_PAD + 16} y={19.5} fontSize={12.5} fontWeight={600} fill={pal.text}>
        {label}
      </text>
      {cols.length > 0 && <line x1={0} x2={w} y1={HEADER_H + 0.5} y2={HEADER_H + 0.5} stroke={pal.border} strokeWidth={1} />}
      {cols.map((c, i) => {
        const top = HEADER_H + 3 + i * ROW_H;
        const lit = hi?.has(c.name);
        if (lod) {
          return (
            <rect key={c.name} x={BOX_PAD} y={top + 7} width={Math.max(20, (w - BOX_PAD * 2) * (0.35 + ((c.name.length * 7) % 40) / 100))} height={6} rx={3} fill={lit ? pal.hi : pal.faint} opacity={0.6} />
          );
        }
        const b = badge(c);
        const t = rowText(c, w);
        return (
          <g key={c.name} data-col={c.name}>
            <rect x={1} y={top} width={w - 2} height={ROW_H} fill={lit ? pal.rowHi : "transparent"} />
            {b && (
              <text x={BOX_PAD} y={top + 13.5} fontSize={8.5} fontWeight={700} fill={pal[b.key]} letterSpacing={0.3}>
                {b.text}
              </text>
            )}
            <text x={BOX_PAD + BADGE_W} y={top + 14} fontSize={12} fill={pal.text}>
              {t.name}
              {!c.nullable && (
                <tspan fill={pal.muted} dx={1.5}>
                  *
                </tspan>
              )}
            </text>
            <text x={w - BOX_PAD} y={top + 13.5} fontSize={10.5} fontFamily={MONO} fill={pal.type} textAnchor="end">
              {t.type}
            </text>
          </g>
        );
      })}
      <rect
        x={0.5}
        y={0.5}
        width={w - 1}
        height={h - 1}
        rx={6}
        fill="none"
        stroke={stroke}
        strokeWidth={strokeWidth}
        strokeDasharray={table.external && state !== "selected" && !match ? "4 3" : undefined}
      />
    </g>
  );
});

type End = "one" | "zeroOne" | "zeroMany";

/** Where a line meets a box and the way it leaves it (+1 right, -1 left). */
interface Anchor {
  x: number;
  y: number;
  dir: 1 | -1;
}

/** Crow's-foot mark at an anchor: lines (`d`) and the "zero" circle. */
function endMark(a: Anchor, end: End): { d: string; circle: Point | null } {
  const at = (t: number) => a.x + a.dir * t;
  switch (end) {
    case "one":
      return { d: `M${at(6)},${a.y - 6}V${a.y + 6}M${at(11)},${a.y - 6}V${a.y + 6}`, circle: null };
    case "zeroOne":
      return { d: `M${at(6)},${a.y - 6}V${a.y + 6}`, circle: { x: at(14), y: a.y } };
    case "zeroMany":
      return { d: `M${a.x},${a.y - 6}L${at(10)},${a.y}L${a.x},${a.y + 6}`, circle: { x: at(15), y: a.y } };
  }
}

export type EdgeState = "normal" | "hi" | "dim";

/** Route corner points as a compact string (cheap to compare in the memo). */
export function packPoints(pts: Point[]): string {
  return pts.map((p) => `${Math.round(p.x * 10) / 10},${Math.round(p.y * 10) / 10}`).join(" ");
}

function unpack(s: string): Point[] {
  return s.split(" ").map((xy) => {
    const [x, y] = xy.split(",");
    return { x: Number(x), y: Number(y) };
  });
}

export const EdgeView = memo(function EdgeView({
  rel,
  pts,
  fromDir,
  toDir,
  state,
  pal,
}: {
  rel: Relation;
  /** Corner points ([`packPoints`]): the first on the referencing box, the last on the referenced one. */
  pts: string;
  fromDir: 1 | -1;
  toDir: 1 | -1;
  state: EdgeState;
  pal: ErPalette;
}) {
  const points = unpack(pts);
  const first = points[0];
  const last = points[points.length - 1];
  const a: Anchor = { x: first.x, y: first.y, dir: fromDir };
  const b: Anchor = { x: last.x, y: last.y, dir: toDir };
  const d = routePath(points);
  const base = rel.virtual ? pal.virtual : pal.edge;
  const color = state === "hi" ? pal.hi : base;
  const width = state === "hi" ? 2 : rel.virtual ? 1.5 : 1.25;
  const child = endMark(a, rel.oneToOne ? "zeroOne" : "zeroMany");
  const parent = endMark(b, rel.optional ? "zeroOne" : "one");
  const mid = rel.inferred ? routeMid(points) : null;
  return (
    <g data-rid={rel.id} opacity={state === "dim" ? 0.14 : undefined} style={{ cursor: "pointer" }}>
      <path d={d} fill="none" stroke="transparent" strokeWidth={10} style={{ pointerEvents: "stroke" }} />
      <path
        d={d}
        fill="none"
        stroke={color}
        strokeWidth={width}
        strokeLinejoin="round"
        strokeDasharray={rel.virtual ? "7 4" : rel.inferred ? "2 3" : undefined}
      />
      <path d={`${child.d}${parent.d}`} fill="none" stroke={color} strokeWidth={width} />
      {[child.circle, parent.circle].map((c, i) =>
        c ? <circle key={i} cx={c.x} cy={c.y} r={3} fill={pal.canvas} stroke={color} strokeWidth={width} /> : null,
      )}
      {mid && (
        <text x={mid.x} y={mid.y + 3.5} fontSize={10} textAnchor="middle" fill={color} stroke={pal.canvas} strokeWidth={3} style={{ paintOrder: "stroke" }}>
          {tr("er.inferred")}</text>
      )}
    </g>
  );
});

export const Frames = memo(function Frames({ frames, label, pal }: { frames: { group: string; rect: Rect }[]; label: (g: string) => string; pal: ErPalette }) {
  return (
    <g>
      {frames.map(({ group, rect }) => (
        <g key={group}>
          <rect x={rect.x} y={rect.y} width={rect.w} height={rect.h} rx={12} fill={pal.frameFill} stroke={pal.frame} strokeWidth={1} />
          <text x={rect.x + 14} y={rect.y + 22} fontSize={13} fontWeight={600} fill={pal.muted}>
            {label(group)}
          </text>
        </g>
      ))}
    </g>
  );
});

/** The whole diagram, small: boxes and frames. The visible area is drawn by the caller. */
export const MinimapBoxes = memo(function MinimapBoxes({
  boxes,
  pos,
  frames,
  pal,
  selected,
}: {
  boxes: SceneBox[];
  pos: Map<string, Point>;
  frames: { group: string; rect: Rect }[];
  pal: ErPalette;
  selected: Set<string> | null;
}) {
  return (
    <g>
      {frames.map(({ group, rect }) => (
        <rect key={group} x={rect.x} y={rect.y} width={rect.w} height={rect.h} rx={12} fill="none" stroke={pal.frame} strokeWidth={6} />
      ))}
      {boxes.map((b) => {
        const p = pos.get(b.id);
        if (!p) return null;
        return <rect key={b.id} x={p.x} y={p.y} width={b.w} height={b.h} rx={4} fill={selected?.has(b.id) ? pal.hi : pal.border} />;
      })}
    </g>
  );
});
