// Orthogonal routing of ER relation lines around the table boxes. No library (elkjs and
// friends are hundreds of KB): a small router in the spirit of libavoid, about 10 KB minified.
//
// 1. Sides: a line leaves the referencing box and enters the referenced one on the left or
//    right side, at the column's row (facing sides when the boxes are apart, the same side when
//    they overlap horizontally, the right side for a self reference).
// 2. Ports: lines that meet the same side of a box at the same row are spread over the row's
//    height, ordered by where their other end is, so they neither overlap nor cross there.
// 3. Paths: A* over a sparse orthogonal grid whose lines are the box outlines (inflated by
//    `MARGIN`) and the ports' rows and stubs. Moves through a box are blocked; the cost is the
//    length, a penalty per bend, per crossing of an earlier line and for running along one.
//    Shorter connections are routed first.
// 4. Nudging: segments of different lines that ended up on the same grid line are spread
//    apart (ordered so they do not cross each other where avoidable), and lone segments move to
//    the middle of their channel.
//
// Incremental: `Router.route` keeps the paths of the last call and, unless asked for a full
// pass, routes again only the lines whose ports moved or that now run through a moved box.
// Dragging one table therefore re-routes its own lines and the few it now covers.

export interface Point {
  x: number;
  y: number;
}

export interface RBox {
  id: string;
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface REnd {
  box: string;
  /** Centre of the row the line attaches to (absolute). */
  y: number;
  /** Height around `y` that ports of the same row may spread over. */
  span: number;
}

export interface REdge {
  id: string;
  /** Referencing side (crow's foot "many"). */
  from: REnd;
  /** Referenced side. */
  to: REnd;
}

export interface Route {
  /** Corner points: the first on `from`'s side, the last on `to`'s side. */
  pts: Point[];
  /** Direction the line leaves the `from` box: +1 right, -1 left. */
  fromDir: 1 | -1;
  toDir: 1 | -1;
  /** No path around the boxes was found (overlapping boxes): a plain three-segment line. */
  fallback: boolean;
}

/** Clearance kept around boxes. */
export const MARGIN = 12;
/** Straight run out of a box before the first bend (room for the crow's-foot marks). */
export const STUB = 22;
/** Distance between ports of one row, and between nudged parallel segments. */
const PORT_GAP = 5;
const NUDGE_GAP = 7;
const BEND = 36;
const CROSS = 30;
/** Extra cost factor per earlier line already on a grid segment. */
const SHARE = 0.3;
/** Search effort: a near-exact A* first; when that runs out, a greedier one (faster on wide
 * diagrams, paths a little less tidy). */
const EXACT_EXPAND = 8000;
const MAX_EXPAND = 150_000;
const GREEDY = 2.2;

type Dir = 0 | 1 | 2 | 3; // +x, -x, +y, -y
const DX = [1, -1, 0, 0];
const DY = [0, 0, 1, -1];
const REVERSE = [1, 0, 3, 2];

// ---- Ports --------------------------------------------------------------------------------------

interface Ports {
  p: Point; // on the from box
  s: Point; // stub end, from side
  t: Point; // stub end, to side
  q: Point; // on the to box
  fromDir: 1 | -1;
  toDir: 1 | -1;
  /** Facing boxes too close for two full stubs: the x of the one vertical between them. */
  direct?: number;
}

/** Narrowest gap between facing boxes that still gets a line straight across. */
const FACING_GAP = MARGIN * 2 + 4;

/** Sides the line leaves `from` and enters `to`. */
export function chooseSides(from: RBox, to: RBox, self: boolean): [1 | -1, 1 | -1] {
  if (self) return [1, 1];
  if (from.x + from.w + FACING_GAP <= to.x) return [1, -1];
  if (to.x + to.w + FACING_GAP <= from.x) return [-1, 1];
  // Overlapping columns: both on the side nearer the other box's centre.
  return from.x + from.w / 2 > to.x + to.w / 2 ? [-1, -1] : [1, 1];
}

/** Ports of every edge, with lines on the same side and row of a box spread apart. */
export function assignPorts(boxes: Map<string, RBox>, edges: REdge[]): Map<string, Ports> {
  type EndRec = { edge: REdge; which: 0 | 1; side: 1 | -1; y: number; span: number; other: number };
  const groups = new Map<string, EndRec[]>();
  const sides = new Map<string, [1 | -1, 1 | -1]>();
  for (const e of edges) {
    const fb = boxes.get(e.from.box);
    const tb = boxes.get(e.to.box);
    if (!fb || !tb) continue;
    const sd = chooseSides(fb, tb, e.from.box === e.to.box);
    sides.set(e.id, sd);
    const add = (r: EndRec, box: string) => {
      const k = `${box}\u001f${r.side}\u001f${Math.round(r.y)}`;
      const l = groups.get(k);
      if (l) l.push(r);
      else groups.set(k, [r]);
    };
    add({ edge: e, which: 0, side: sd[0], y: e.from.y, span: e.from.span, other: e.to.y }, e.from.box);
    add({ edge: e, which: 1, side: sd[1], y: e.to.y, span: e.to.span, other: e.from.y }, e.to.box);
  }
  const ys = new Map<string, [number, number]>();
  for (const l of groups.values()) {
    l.sort((a, b) => a.other - b.other || (a.edge.id < b.edge.id ? -1 : a.edge.id > b.edge.id ? 1 : a.which - b.which));
    const n = l.length;
    const gap = n > 1 ? Math.min(PORT_GAP, Math.max(0, l[0].span - 4) / (n - 1)) : 0;
    l.forEach((r, i) => {
      const y = r.y + (i - (n - 1) / 2) * gap;
      const cur = ys.get(r.edge.id) ?? [r.edge.from.y, r.edge.to.y];
      cur[r.which] = y;
      ys.set(r.edge.id, cur);
    });
  }
  const out = new Map<string, Ports>();
  for (const e of edges) {
    const sd = sides.get(e.id);
    if (!sd) continue;
    const fb = boxes.get(e.from.box)!;
    const tb = boxes.get(e.to.box)!;
    const [fy, ty] = ys.get(e.id)!;
    const px = sd[0] > 0 ? fb.x + fb.w : fb.x;
    const qx = sd[1] > 0 ? tb.x + tb.w : tb.x;
    const close = sd[0] !== sd[1] && Math.abs(qx - px) < STUB * 2;
    out.set(e.id, {
      p: { x: px, y: fy },
      s: { x: px + sd[0] * STUB, y: fy },
      t: { x: qx + sd[1] * STUB, y: ty },
      q: { x: qx, y: ty },
      fromDir: sd[0],
      toDir: sd[1],
      ...(close ? { direct: Math.round((px + qx) / 2) } : {}),
    });
  }
  return out;
}

// ---- Grid ---------------------------------------------------------------------------------------

function uniqSorted(v: number[]): number[] {
  v.sort((a, b) => a - b);
  const out: number[] = [];
  for (const x of v) if (out.length === 0 || x - out[out.length - 1] > 0.01) out.push(x);
  return out;
}

/** Index of the first value >= v - eps. */
function lowerBound(a: number[], v: number): number {
  let lo = 0;
  let hi = a.length;
  while (lo < hi) {
    const m = (lo + hi) >> 1;
    if (a[m] < v - 0.01) lo = m + 1;
    else hi = m;
  }
  return lo;
}

function indexOf(a: number[], v: number): number {
  const i = lowerBound(a, v);
  return i < a.length && Math.abs(a[i] - v) <= 0.01 ? i : -1;
}

class Grid {
  xs: number[];
  ys: number[];
  nx: number;
  ny: number;
  /** Segment (i,j)→(i+1,j) / (i,j)→(i,j+1) runs through a box. */
  blockH: Uint8Array;
  blockV: Uint8Array;
  useH: Uint16Array;
  useV: Uint16Array;

  constructor(obstacles: RBox[], xs: number[], ys: number[]) {
    for (const o of obstacles) {
      xs.push(o.x, o.x + o.w);
      ys.push(o.y, o.y + o.h);
    }
    this.xs = uniqSorted(xs);
    this.ys = uniqSorted(ys);
    this.nx = this.xs.length;
    this.ny = this.ys.length;
    const n = this.nx * this.ny;
    this.blockH = new Uint8Array(n);
    this.blockV = new Uint8Array(n);
    this.useH = new Uint16Array(n);
    this.useV = new Uint16Array(n);
    const { nx } = this;
    for (const o of obstacles) {
      const a = indexOf(this.xs, o.x);
      const b = indexOf(this.xs, o.x + o.w);
      const c = indexOf(this.ys, o.y);
      const d = indexOf(this.ys, o.y + o.h);
      // Rows strictly inside: horizontal moves across the box are blocked.
      for (let j = c + 1; j < d; j++) for (let i = a; i < b; i++) this.blockH[j * nx + i] = 1;
      // Columns strictly inside: vertical moves blocked.
      for (let i = a + 1; i < b; i++) for (let j = c; j < d; j++) this.blockV[j * nx + i] = 1;
    }
  }

  /** Counts a path's segments as used (for the sharing and crossing costs). */
  mark(pts: Point[]) {
    for (let k = 0; k + 1 < pts.length; k++) {
      const a = pts[k];
      const b = pts[k + 1];
      if (Math.abs(a.y - b.y) < 0.01) {
        const j = indexOf(this.ys, a.y);
        if (j < 0) continue;
        const i1 = lowerBound(this.xs, Math.min(a.x, b.x));
        const i2 = lowerBound(this.xs, Math.max(a.x, b.x));
        for (let i = i1; i < i2; i++) this.useH[j * this.nx + i]++;
      } else {
        const i = indexOf(this.xs, a.x);
        if (i < 0) continue;
        const j1 = lowerBound(this.ys, Math.min(a.y, b.y));
        const j2 = lowerBound(this.ys, Math.max(a.y, b.y));
        for (let j = j1; j < j2; j++) this.useV[j * this.nx + i]++;
      }
    }
  }
}

// Search buffers, reused between calls (grown as needed).
let gBuf = new Float32Array(0);
let stampBuf = new Uint32Array(0);
let parentBuf = new Int32Array(0);
let stamp = 0;
export let lastExpanded = 0;
let heapF = new Float64Array(1024);
let heapS = new Int32Array(1024);

function ensure(n: number) {
  if (gBuf.length < n) {
    const size = Math.max(n, gBuf.length * 2);
    gBuf = new Float32Array(size);
    stampBuf = new Uint32Array(size);
    parentBuf = new Int32Array(size);
    stamp = 0;
  }
  stamp++;
  if (stamp >= 0xffffffff) {
    stampBuf.fill(0);
    stamp = 1;
  }
}

/** A* from the `s` stub to the `t` stub; the corner points between them, or null. */
function search(grid: Grid, ports: Ports, weight: number, limit: number): Point[] | null {
  const { xs, ys, nx, ny, blockH, blockV, useH, useV } = grid;
  const si = indexOf(xs, ports.s.x);
  const sj = indexOf(ys, ports.s.y);
  const ti = indexOf(xs, ports.t.x);
  const tj = indexOf(ys, ports.t.y);
  if (si < 0 || sj < 0 || ti < 0 || tj < 0) return null;
  const states = nx * ny * 4;
  ensure(states + 1);
  const GOAL = states;
  const startDir: Dir = ports.fromDir > 0 ? 0 : 1;
  // The last move into the `to` port runs toward the box.
  const endDir: Dir = ports.toDir > 0 ? 1 : 0;
  const tx = xs[ti];
  const ty = ys[tj];
  let size = 0;
  const push = (f: number, s: number) => {
    if (size >= heapF.length) {
      const nf = new Float64Array(heapF.length * 2);
      nf.set(heapF);
      heapF = nf;
      const ns = new Int32Array(heapS.length * 2);
      ns.set(heapS);
      heapS = ns;
    }
    let i = size++;
    while (i > 0) {
      const p = (i - 1) >> 1;
      if (heapF[p] <= f) break;
      heapF[i] = heapF[p];
      heapS[i] = heapS[p];
      i = p;
    }
    heapF[i] = f;
    heapS[i] = s;
  };
  const pop = (): number => {
    const top = heapS[0];
    const f = heapF[--size];
    const s = heapS[size];
    let i = 0;
    for (;;) {
      let c = 2 * i + 1;
      if (c >= size) break;
      if (c + 1 < size && heapF[c + 1] < heapF[c]) c++;
      if (heapF[c] >= f) break;
      heapF[i] = heapF[c];
      heapS[i] = heapS[c];
      i = c;
    }
    heapF[i] = f;
    heapS[i] = s;
    return top;
  };
  const h = (i: number, j: number) => {
    const dx = Math.abs(xs[i] - tx);
    const dy = Math.abs(ys[j] - ty);
    return (dx + dy) * weight + (dx > 0.01 && dy > 0.01 ? BEND : 0);
  };
  const start = (sj * nx + si) * 4 + startDir;
  gBuf[start] = 0;
  stampBuf[start] = stamp;
  parentBuf[start] = -1;
  push(h(si, sj), start);
  let expanded = 0;
  let found = false;
  while (size > 0) {
    const st = pop();
    if (st === GOAL) {
      found = true;
      break;
    }
    if (++expanded > limit) break;
    const g = gBuf[st];
    const d = (st & 3) as Dir;
    const node = st >> 2;
    const i = node % nx;
    const j = (node - i) / nx;
    if (i === ti && j === tj) {
      // Into the port: straight on, or one more bend; never back out of it.
      if (d !== REVERSE[endDir]) {
        const cost = g + (d === endDir ? 0 : BEND);
        if (stampBuf[GOAL] !== stamp || cost < gBuf[GOAL]) {
          stampBuf[GOAL] = stamp;
          gBuf[GOAL] = cost;
          parentBuf[GOAL] = st;
          push(cost, GOAL);
        }
      }
    }
    for (let nd = 0 as Dir; nd < 4; nd = (nd + 1) as Dir) {
      if (nd === REVERSE[d]) continue;
      const ni = i + DX[nd];
      const nj = j + DY[nd];
      if (ni < 0 || nj < 0 || ni >= nx || nj >= ny) continue;
      let len: number;
      let used: number;
      if (nd < 2) {
        const seg = j * nx + Math.min(i, ni);
        if (blockH[seg]) continue;
        len = Math.abs(xs[ni] - xs[i]);
        used = useH[seg];
      } else {
        const seg = Math.min(j, nj) * nx + i;
        if (blockV[seg]) continue;
        len = Math.abs(ys[nj] - ys[j]);
        used = useV[seg];
      }
      let cost = g + len * (1 + used * SHARE) + (nd === d ? 0 : BEND);
      // Passing straight through a node where an earlier line runs across.
      const nn = nj * nx + ni;
      if (nd < 2) {
        if (nj > 0 && nj < ny - 1 && useV[nn - nx] && useV[nn]) cost += CROSS;
      } else if (ni > 0 && ni < nx - 1 && useH[nn - 1] && useH[nn]) cost += CROSS;
      const ns = nn * 4 + nd;
      if (stampBuf[ns] === stamp && gBuf[ns] <= cost) continue;
      stampBuf[ns] = stamp;
      gBuf[ns] = cost;
      parentBuf[ns] = st;
      push(cost + h(ni, nj), ns);
    }
  }
  lastExpanded = expanded;
  if (!found) return null;
  const nodes: Point[] = [];
  for (let st = parentBuf[GOAL]; st >= 0; st = parentBuf[st]) {
    const node = st >> 2;
    const i = node % nx;
    nodes.push({ x: xs[i], y: ys[(node - i) / nx] });
  }
  nodes.reverse();
  return nodes;
}

/** Drops repeated points and the middle of straight runs. */
export function simplify(pts: Point[]): Point[] {
  const out: Point[] = [];
  for (const p of pts) {
    const last = out[out.length - 1];
    if (last && Math.abs(last.x - p.x) < 0.01 && Math.abs(last.y - p.y) < 0.01) continue;
    if (out.length >= 2) {
      const a = out[out.length - 2];
      const b = last;
      const straight = (Math.abs(a.x - b.x) < 0.01 && Math.abs(b.x - p.x) < 0.01) || (Math.abs(a.y - b.y) < 0.01 && Math.abs(b.y - p.y) < 0.01);
      if (straight) {
        out[out.length - 1] = { x: p.x, y: p.y };
        continue;
      }
    }
    out.push({ x: p.x, y: p.y });
  }
  return out;
}

function fallbackPath(pt: Ports): Point[] {
  const mx = pt.fromDir !== pt.toDir ? (pt.s.x + pt.t.x) / 2 : pt.fromDir > 0 ? Math.max(pt.s.x, pt.t.x) : Math.min(pt.s.x, pt.t.x);
  return simplify([pt.p, pt.s, { x: mx, y: pt.s.y }, { x: mx, y: pt.t.y }, pt.t, pt.q]);
}

/** A segment runs through the inside of a box (touching its outline is fine). */
export function segmentHitsBox(a: Point, b: Point, r: RBox, inset = 0.5): boolean {
  const x1 = r.x + inset;
  const x2 = r.x + r.w - inset;
  const y1 = r.y + inset;
  const y2 = r.y + r.h - inset;
  if (x1 >= x2 || y1 >= y2) return false;
  const lx = Math.min(a.x, b.x);
  const hx = Math.max(a.x, b.x);
  const ly = Math.min(a.y, b.y);
  const hy = Math.max(a.y, b.y);
  return lx < x2 && hx > x1 && ly < y2 && hy > y1;
}

function inflate(b: RBox, m: number): RBox {
  return { id: b.id, x: b.x - m, y: b.y - m, w: b.w + 2 * m, h: b.h + 2 * m };
}

// ---- Nudging ------------------------------------------------------------------------------------

interface Seg {
  route: Point[];
  k: number; // segment pts[k] → pts[k+1]
  c: number; // x (vertical) or y (horizontal)
  lo: number;
  hi: number;
  /** Which way the lines at the low / high end turn (-1, +1, 0 at a port). */
  dLo: number;
  dHi: number;
  /** Allowed range of `c` (ports keep their stubs). */
  min: number;
  max: number;
}

/**
 * Spreads apart segments of different lines on the same grid line, and moves lone segments to
 * the middle of their channel. `vertical`: the segments are vertical (`c` is x).
 */
function nudge(routes: Point[][], boxes: RBox[], vertical: boolean, portDirs: [number, number][]) {
  const X = vertical ? "x" : "y";
  const Y = vertical ? "y" : "x";
  const segs: Seg[] = [];
  routes.forEach((pts, r) => {
    for (let k = 0; k + 1 < pts.length; k++) {
      const a = pts[k];
      const b = pts[k + 1];
      const isVert = Math.abs(a.x - b.x) < 0.01;
      if (isVert !== vertical) continue;
      // Port stubs stay on their row.
      if (!vertical && (k === 0 || k + 2 === pts.length)) continue;
      const lowFirst = a[Y] <= b[Y];
      const lowEnd = lowFirst ? k : k + 1;
      const highEnd = lowFirst ? k + 1 : k;
      const turn = (end: number) => {
        const nb = end === k ? pts[k - 1] : pts[k + 2];
        if (!nb) return 0;
        return Math.sign(nb[X] - a[X]);
      };
      let min = -Infinity;
      let max = Infinity;
      // A vertical next to a port keeps the stub long enough for the end marks.
      if (vertical && k === 1) {
        const p = pts[0];
        if (portDirs[r][0] > 0) min = p.x + STUB - 6;
        else max = p.x - STUB + 6;
      }
      if (vertical && k + 2 === pts.length - 1) {
        const q = pts[pts.length - 1];
        if (portDirs[r][1] > 0) min = Math.max(min, q.x + STUB - 6);
        else max = Math.min(max, q.x - STUB + 6);
      }
      // Boxes closer than two stubs: the vertical between them stays in the middle.
      if (min > max) min = max = (min + max) / 2;
      segs.push({ route: pts, k, c: a[X], lo: Math.min(a[Y], b[Y]), hi: Math.max(a[Y], b[Y]), dLo: turn(lowEnd), dHi: turn(highEnd), min, max });
    }
  });
  if (segs.length === 0) return;

  // Free room on both sides of a segment: up to the nearest box overlapping its extent.
  const room = (c: number, lo: number, hi: number): [number, number] => {
    let left = -Infinity;
    let right = Infinity;
    for (const b of boxes) {
      const blo = vertical ? b.y : b.x;
      const bhi = vertical ? b.y + b.h : b.x + b.w;
      if (bhi < lo - 1 || blo > hi + 1) continue;
      const c1 = vertical ? b.x : b.y;
      const c2 = vertical ? b.x + b.w : b.y + b.h;
      if (c2 <= c + 0.5) left = Math.max(left, c2);
      else if (c1 >= c - 0.5) right = Math.min(right, c1);
    }
    return [left, right];
  };

  // Crossings caused by putting `s` before (lower `c` than) `t`.
  const cost = (s: Seg, t: Seg) => {
    let n = 0;
    // s's ends turning toward +c pass over t where they lie inside t's extent.
    if (s.dLo > 0 && s.lo > t.lo && s.lo < t.hi) n++;
    if (s.dHi > 0 && s.hi > t.lo && s.hi < t.hi) n++;
    if (t.dLo < 0 && t.lo > s.lo && t.lo < s.hi) n++;
    if (t.dHi < 0 && t.hi > s.lo && t.hi < s.hi) n++;
    return n;
  };

  segs.sort((a, b) => a.c - b.c || a.lo - b.lo);
  const placed: { c: number; lo: number; hi: number }[] = [];
  let i = 0;
  while (i < segs.length) {
    let j = i;
    while (j < segs.length && Math.abs(segs[j].c - segs[i].c) < 0.01) j++;
    const line = segs.slice(i, j);
    i = j;
    // Clusters of segments that overlap along the line.
    line.sort((a, b) => a.lo - b.lo);
    let start = 0;
    while (start < line.length) {
      let end = start + 1;
      let reach = line[start].hi;
      while (end < line.length && line[end].lo < reach - 0.5) {
        reach = Math.max(reach, line[end].hi);
        end++;
      }
      const cl = line.slice(start, end);
      start = end;
      const c0 = cl[0].c;
      const lo = Math.min(...cl.map((s) => s.lo));
      const hi = Math.max(...cl.map((s) => s.hi));
      const [left, right] = room(c0, lo, hi);
      // Order: insertion sort with the pairwise crossing count (stable, deterministic).
      for (let a = 1; a < cl.length; a++) {
        const s = cl[a];
        let b = a - 1;
        while (b >= 0 && cost(cl[b], s) > cost(s, cl[b])) {
          cl[b + 1] = cl[b];
          b--;
        }
        cl[b + 1] = s;
      }
      const n = cl.length;
      let centre = c0;
      // A lone segment (or bundle) between two boxes moves to the middle of the channel when
      // nothing else runs there.
      if (Number.isFinite(left) && Number.isFinite(right) && right - left < 600) {
        const alone =
          !segs.some((o) => o.c > left && o.c < right && o.lo < hi && o.hi > lo && !cl.includes(o)) &&
          !placed.some((o) => o.c > left && o.c < right && o.lo < hi && o.hi > lo);
        if (alone) centre = (left + right) / 2;
      }
      const half = Math.min(centre - left, right - centre) - 4;
      const gap = n > 1 ? Math.max(1.5, Math.min(NUDGE_GAP, (2 * half) / (n - 1))) : 0;
      cl.forEach((s, idx) => {
        let c = centre + (idx - (n - 1) / 2) * gap;
        c = Math.min(s.max, Math.max(s.min, c));
        s.route[s.k][X] = c;
        s.route[s.k + 1][X] = c;
        placed.push({ c, lo: s.lo, hi: s.hi });
      });
    }
  }
}

// ---- Router -------------------------------------------------------------------------------------

interface Cached {
  sig: string;
  raw: Point[];
  fallback: boolean;
}

export interface RouteStats {
  /** Lines routed in this call (the rest reused). */
  routed: number;
  ms: number;
}

export class Router {
  private cache = new Map<string, Cached>();
  private boxSig = new Map<string, string>();
  /** The last call. */
  stats: RouteStats = { routed: 0, ms: 0 };
  /** Every call so far (a frame may route more than once, e.g. React's development double render). */
  totals: RouteStats = { routed: 0, ms: 0 };

  /** Routes every edge. `full`: ignore what the last call found. */
  route(boxList: RBox[], edges: REdge[], full = false): Map<string, Route> {
    const t0 = performance.now();
    const boxes = new Map(boxList.map((b) => [b.id, b]));
    const ports = assignPorts(boxes, edges);

    // Boxes that moved or changed size since the last call.
    const changed: RBox[] = [];
    const sigs = new Map<string, string>();
    for (const b of boxList) {
      const s = `${b.x},${b.y},${b.w},${b.h}`;
      sigs.set(b.id, s);
      if (this.boxSig.get(b.id) !== s) changed.push(inflate(b, MARGIN - 1));
    }
    this.boxSig = sigs;

    const keep = new Map<string, Cached>();
    const todo: REdge[] = [];
    for (const e of edges) {
      const pt = ports.get(e.id);
      if (!pt) continue;
      const sig = `${pt.p.x},${pt.p.y},${pt.q.x},${pt.q.y},${pt.fromDir},${pt.toDir}`;
      const c = full ? undefined : this.cache.get(e.id);
      if (c && c.sig === sig && (!c.fallback || changed.length === 0) && !hits(c.raw, changed)) keep.set(e.id, c);
      else todo.push(e);
    }

    if (todo.length > 0) {
      const obstacles = boxList.map((b) => inflate(b, MARGIN));
      const xs: number[] = [];
      const ys: number[] = [];
      for (const pt of ports.values()) {
        xs.push(pt.s.x, pt.t.x);
        ys.push(pt.s.y, pt.t.y);
      }
      for (const c of keep.values()) for (const p of c.raw) {
        xs.push(p.x);
        ys.push(p.y);
      }
      const grid = new Grid(obstacles, xs, ys);
      for (const c of keep.values()) grid.mark(c.raw);
      // Short connections first: they have the fewest choices.
      todo.sort((a, b) => {
        const pa = ports.get(a.id)!;
        const pb = ports.get(b.id)!;
        const da = Math.abs(pa.s.x - pa.t.x) + Math.abs(pa.s.y - pa.t.y);
        const db = Math.abs(pb.s.x - pb.t.x) + Math.abs(pb.s.y - pb.t.y);
        return da - db || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);
      });
      for (const e of todo) {
        const pt = ports.get(e.id)!;
        const sig = `${pt.p.x},${pt.p.y},${pt.q.x},${pt.q.y},${pt.fromDir},${pt.toDir}`;
        // A stub inside another box (boxes dragged onto each other): no way round it.
        if (pt.direct !== undefined) {
          const raw = simplify([pt.p, { x: pt.direct, y: pt.p.y }, { x: pt.direct, y: pt.q.y }, pt.q]);
          const others = boxList.filter((b) => b.id !== e.from.box && b.id !== e.to.box);
          if (!hits(raw, others.map((b) => inflate(b, MARGIN - 1)))) {
            grid.mark(raw);
            keep.set(e.id, { sig, raw, fallback: false });
            continue;
          }
        }
        const buried = obstacles.some((o) => inside(pt.s, o) || inside(pt.t, o));
        const mid = buried ? null : (search(grid, pt, 1.05, EXACT_EXPAND) ?? search(grid, pt, GREEDY, MAX_EXPAND));
        if (mid) {
          const raw = simplify([pt.p, ...mid, pt.q]);
          grid.mark(raw);
          keep.set(e.id, { sig, raw, fallback: false });
        } else {
          keep.set(e.id, { sig, raw: fallbackPath(pt), fallback: true });
        }
      }
    }
    this.cache = keep;

    // Nudge copies, so the cache keeps the grid-aligned paths.
    const ids: string[] = [];
    const routes: Point[][] = [];
    const dirs: [number, number][] = [];
    for (const e of edges) {
      const c = keep.get(e.id);
      const pt = ports.get(e.id);
      if (!c || !pt) continue;
      ids.push(e.id);
      routes.push(c.raw.map((p) => ({ x: p.x, y: p.y })));
      dirs.push([pt.fromDir, pt.toDir]);
    }
    nudge(routes, boxList, true, dirs);
    nudge(routes, boxList, false, dirs);
    const out = new Map<string, Route>();
    ids.forEach((id, i) => {
      const pt = ports.get(id)!;
      out.set(id, { pts: simplify(routes[i]), fromDir: pt.fromDir, toDir: pt.toDir, fallback: keep.get(id)!.fallback });
    });
    this.stats = { routed: todo.length, ms: performance.now() - t0 };
    this.totals = { routed: this.totals.routed + this.stats.routed, ms: this.totals.ms + this.stats.ms };
    return out;
  }
}

function inside(p: Point, o: RBox): boolean {
  return p.x > o.x + 0.01 && p.x < o.x + o.w - 0.01 && p.y > o.y + 0.01 && p.y < o.y + o.h - 0.01;
}

function hits(pts: Point[], rects: RBox[]): boolean {
  if (rects.length === 0) return false;
  for (let k = 0; k + 1 < pts.length; k++) for (const r of rects) if (segmentHitsBox(pts[k], pts[k + 1], r, 0)) return true;
  return false;
}

/** One-off routing (tests, exports). */
export function routeAll(boxes: RBox[], edges: REdge[]): Map<string, Route> {
  return new Router().route(boxes, edges, true);
}

// ---- Drawing helpers ----------------------------------------------------------------------------

/** SVG path of a route with rounded corners. */
export function routePath(pts: Point[], radius = 6): string {
  if (pts.length === 0) return "";
  let d = `M${r2(pts[0].x)},${r2(pts[0].y)}`;
  for (let k = 1; k < pts.length - 1; k++) {
    const a = pts[k - 1];
    const b = pts[k];
    const c = pts[k + 1];
    const l1 = Math.abs(b.x - a.x) + Math.abs(b.y - a.y);
    const l2 = Math.abs(c.x - b.x) + Math.abs(c.y - b.y);
    const r = Math.min(radius, l1 / 2, l2 / 2);
    const ux = Math.sign(b.x - a.x);
    const uy = Math.sign(b.y - a.y);
    const vx = Math.sign(c.x - b.x);
    const vy = Math.sign(c.y - b.y);
    d += `L${r2(b.x - ux * r)},${r2(b.y - uy * r)}Q${r2(b.x)},${r2(b.y)} ${r2(b.x + vx * r)},${r2(b.y + vy * r)}`;
  }
  const z = pts[pts.length - 1];
  return `${d}L${r2(z.x)},${r2(z.y)}`;
}

function r2(v: number): number {
  return Math.round(v * 100) / 100;
}

/** The point halfway along a route (for labels). */
export function routeMid(pts: Point[]): Point {
  let total = 0;
  for (let k = 0; k + 1 < pts.length; k++) total += Math.abs(pts[k + 1].x - pts[k].x) + Math.abs(pts[k + 1].y - pts[k].y);
  let left = total / 2;
  for (let k = 0; k + 1 < pts.length; k++) {
    const a = pts[k];
    const b = pts[k + 1];
    const l = Math.abs(b.x - a.x) + Math.abs(b.y - a.y);
    if (left <= l && l > 0) return { x: a.x + ((b.x - a.x) * left) / l, y: a.y + ((b.y - a.y) * left) / l };
    left -= l;
  }
  return pts[0] ?? { x: 0, y: 0 };
}

/** Crossings between the routes' segments (tests and measurements). */
export function countCrossings(routes: Point[][]): number {
  type S = { a: Point; b: Point; r: number };
  const hs: S[] = [];
  const vs: S[] = [];
  routes.forEach((pts, r) => {
    for (let k = 0; k + 1 < pts.length; k++) {
      const s = { a: pts[k], b: pts[k + 1], r };
      if (Math.abs(s.a.y - s.b.y) < 0.01) hs.push(s);
      else vs.push(s);
    }
  });
  let n = 0;
  for (const h of hs) {
    const x1 = Math.min(h.a.x, h.b.x);
    const x2 = Math.max(h.a.x, h.b.x);
    for (const v of vs) {
      if (v.r === h.r) continue;
      const y1 = Math.min(v.a.y, v.b.y);
      const y2 = Math.max(v.a.y, v.b.y);
      if (v.a.x > x1 + 0.5 && v.a.x < x2 - 0.5 && h.a.y > y1 + 0.5 && h.a.y < y2 - 0.5) n++;
    }
  }
  return n;
}
