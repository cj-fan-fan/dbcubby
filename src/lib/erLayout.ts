// Automatic layout of an ER diagram. No library: a small layered layout per connected group of
// tables, packed per schema. Deterministic (same input → same output: every choice is
// ordered by id, nothing random) and linear-ish, so 300 tables lay out in a few milliseconds.
//
// 1. Tables are grouped by schema (`group`); each group is laid out on its own and framed.
// 2. In a group, tables linked by relations form components. A component is layered left to
//    right: referenced tables first, the tables that reference them in the next column (longest
//    path; cycles are broken at the table with the smallest id), then each table moves towards
//    the median layer of the tables it relates to, as far as its parents and children allow.
// 3. A column taller than about the square root of the component's area is split into several
//    side by side, so a table referenced by a hundred others does not make one endless column.
//    Tables linked only to the left go to the left part, those linked to the right to the right
//    part, so their lines do not cross the other parts.
// 4. Order inside columns: depth-first discovery, then median sweeps that keep the order with
//    the fewest crossings, then swaps of neighbours that remove crossings (transposition). A relation spanning several columns gets a small dummy node in
//    each column it passes, so it takes part in the ordering and keeps a corridor free for its
//    line. Vertical positions follow the neighbours without overlapping; the gap between two
//    columns grows with the number of lines running through it.
// 5. Components (largest first) and then single tables are shelf-packed into rows; groups the same.
//
// Lines are not drawn here: lib/erRoute.ts routes them around the boxes.

export interface LNode {
  id: string;
  /** Schema (or "" when there is only one). */
  group: string;
  w: number;
  h: number;
}

/** `from` references `to` (child → parent). */
export interface LEdge {
  from: string;
  to: string;
}

export interface Point {
  x: number;
  y: number;
}

export interface Rect {
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface LayoutResult {
  pos: Map<string, Point>;
  width: number;
  height: number;
}

export const GAP_X = 110;
const GAP_X_MAX = 260;
export const GAP_Y = 40;
/** Height of the corridor a long relation keeps open in a column it passes. */
const DUMMY_H = 4;
const COMP_GAP = 90;
export const GROUP_PAD = 34;
export const GROUP_LABEL = 26;
const GROUP_GAP = 110;

const byId = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0);

interface Block {
  key: string;
  w: number;
  h: number;
  pos: Map<string, Point>;
}

/** Rows of blocks no wider than `target` (wider blocks get a row of their own). */
function shelfPack(blocks: Block[], gap: number, target: number): { pos: Map<string, Point>; w: number; h: number } {
  const pos = new Map<string, Point>();
  let x = 0;
  let y = 0;
  let rowH = 0;
  let w = 0;
  for (const b of blocks) {
    if (x > 0 && x + b.w > target) {
      y += rowH + gap;
      x = 0;
      rowH = 0;
    }
    for (const [id, p] of b.pos) pos.set(id, { x: p.x + x, y: p.y + y });
    x += b.w + gap;
    rowH = Math.max(rowH, b.h);
    w = Math.max(w, x - gap);
  }
  return { pos, w, h: y + rowH };
}

function targetWidth(blocks: Block[], gap: number, ratio: number): number {
  const area = blocks.reduce((a, b) => a + (b.w + gap) * (b.h + gap), 0);
  return Math.max(Math.max(0, ...blocks.map((b) => b.w)), Math.sqrt(area) * ratio);
}

/** Layered left-to-right layout of one connected component. */
function layoutComponent(ids: string[], nodes: Map<string, LNode>, edges: LEdge[]): Block {
  const inComp = new Set(ids);
  const parents = new Map<string, string[]>(ids.map((id) => [id, []]));
  const children = new Map<string, string[]>(ids.map((id) => [id, []]));
  for (const e of edges) {
    if (e.from === e.to || !inComp.has(e.from) || !inComp.has(e.to)) continue;
    parents.get(e.from)!.push(e.to);
    children.get(e.to)!.push(e.from);
  }
  for (const l of parents.values()) l.sort(byId);
  for (const l of children.values()) l.sort(byId);

  // Layers: longest path from the tables that reference nothing; a cycle is broken at the
  // remaining table with the smallest id (it becomes a root).
  const layer = new Map<string, number>();
  const pending = new Map<string, number>(ids.map((id) => [id, new Set(parents.get(id)).size]));
  const done = new Set<string>();
  const queue = ids.filter((id) => pending.get(id) === 0);
  for (const id of queue) layer.set(id, 0);
  while (done.size < ids.length) {
    if (queue.length === 0) {
      const next = ids.find((id) => !done.has(id) && !queue.includes(id))!;
      layer.set(next, Math.max(0, ...parents.get(next)!.filter((p) => done.has(p)).map((p) => layer.get(p)! + 1)));
      queue.push(next);
    }
    queue.sort(byId);
    const id = queue.shift()!;
    if (done.has(id)) continue;
    done.add(id);
    for (const c of new Set(children.get(id))) {
      if (done.has(c)) continue;
      layer.set(c, Math.max(layer.get(c) ?? 0, layer.get(id)! + 1));
      const left = pending.get(c)! - 1;
      pending.set(c, left);
      if (left === 0) queue.push(c);
    }
  }

  // Tables pulled towards the tables they relate to: each moves, inside the room its parents
  // and children leave it, to the median layer of its neighbours (a table referenced only by
  // a table far right comes next to it instead of staying in the first column). Shorter
  // relations: fewer long lines through other columns, fewer crossings.
  for (let pass = 0; pass < 4; pass++) {
    let moved = false;
    for (const id of [...ids].sort((a, b) => layer.get(b)! - layer.get(a)! || byId(a, b))) {
      const l = layer.get(id)!;
      const ps = parents.get(id)!.filter((p) => layer.get(p)! < l);
      const cs = children.get(id)!.filter((c) => layer.get(c)! > l);
      if (ps.length + cs.length === 0) continue;
      const lo = ps.length ? Math.max(...ps.map((p) => layer.get(p)!)) + 1 : -Infinity;
      const hi = cs.length ? Math.min(...cs.map((c) => layer.get(c)!)) - 1 : Infinity;
      const ns = [...ps, ...cs].map((n) => layer.get(n)!).sort((a, b) => a - b);
      // Lower median: ties move nowhere.
      let want = ns[(ns.length - 1) >> 1];
      if (ns.length % 2 === 0) {
        const a = ns[ns.length / 2 - 1];
        const b = ns[ns.length / 2];
        want = l >= a && l <= b ? l : Math.abs(l - a) < Math.abs(l - b) ? a : b;
      }
      const next = Math.min(hi, Math.max(lo, want));
      if (next !== l && Number.isFinite(next)) {
        layer.set(id, next);
        moved = true;
      }
    }
    if (!moved) break;
  }
  {
    const min = Math.min(...ids.map((id) => layer.get(id)!));
    if (min !== 0) for (const id of ids) layer.set(id, layer.get(id)! - min);
  }

  // Long relations get a dummy node in every layer they pass, so ordering sees them (fewer
  // crossings) and placement keeps a corridor open for their line.
  const size = new Map<string, { w: number; h: number }>(ids.map((id) => [id, nodes.get(id)!]));
  const up = new Map<string, string[]>(ids.map((id) => [id, [...parents.get(id)!]]));
  const down = new Map<string, string[]>(ids.map((id) => [id, [...children.get(id)!]]));
  const dummies = new Set<string>();
  const seenPair = new Set<string>();
  let dn = 0;
  for (const c of ids) {
    for (const p of parents.get(c)!) {
      const lc = layer.get(c)!;
      const lp = layer.get(p)!;
      if (Math.abs(lc - lp) <= 1 || seenPair.has(`${c}\u001f${p}`)) continue;
      seenPair.add(`${c}\u001f${p}`);
      // Replace c → p with a chain through the layers between them.
      const step = lc > lp ? -1 : 1;
      let prev = c;
      up.set(c, up.get(c)!.filter((x) => x !== p));
      down.set(p, down.get(p)!.filter((x) => x !== c));
      for (let l = lc + step; l !== lp; l += step) {
        const d = `\u0000d${dn++}`;
        dummies.add(d);
        layer.set(d, l);
        size.set(d, { w: 0, h: DUMMY_H });
        up.set(d, []);
        down.set(d, []);
        up.get(prev)!.push(d);
        down.get(d)!.push(prev);
        prev = d;
      }
      up.get(prev)!.push(p);
      down.get(p)!.push(prev);
    }
  }
  const all = [...ids, ...dummies];
  const neighbours = (id: string) => [...up.get(id)!, ...down.get(id)!];

  // Initial order: depth-first from the roots, children in id order.
  const order: string[] = [];
  const seen = new Set<string>();
  const visit = (id: string) => {
    const stack = [id];
    while (stack.length) {
      const n = stack.pop()!;
      if (seen.has(n)) continue;
      seen.add(n);
      order.push(n);
      const next = [...down.get(n)!, ...up.get(n)!].filter((x) => !seen.has(x));
      for (let i = next.length - 1; i >= 0; i--) stack.push(next[i]);
    }
  };
  for (const id of [...ids].sort((a, b) => layer.get(a)! - layer.get(b)! || byId(a, b))) visit(id);
  for (const d of dummies) if (!seen.has(d)) visit(d);
  const nLayers = Math.max(...all.map((id) => layer.get(id)!)) + 1;
  let layers: string[][] = Array.from({ length: nLayers }, () => []);
  for (const id of order) layers[layer.get(id)!].push(id);

  // Barycenter sweeps: rank by the mean relative position of neighbours on the side just set.
  // The order with the fewest crossings between neighbouring layers wins.
  const rank = new Map<string, number>();
  const setRanks = (l: string[]) => l.forEach((id, i) => rank.set(id, l.length > 1 ? i / (l.length - 1) : 0.5));
  layers.forEach(setRanks);
  const crossings = () => {
    let n = 0;
    for (let li = 0; li + 1 < layers.length; li++) {
      const pos = new Map(layers[li + 1].map((id, i) => [id, i]));
      const pairs: [number, number][] = [];
      layers[li].forEach((id, i) => {
        for (const nb of neighbours(id)) {
          const j = pos.get(nb);
          if (j !== undefined) pairs.push([i, j]);
        }
      });
      pairs.sort((a, b) => a[0] - b[0] || a[1] - b[1]);
      for (let a = 0; a < pairs.length; a++) for (let b = a + 1; b < pairs.length; b++) if (pairs[a][0] < pairs[b][0] && pairs[a][1] > pairs[b][1]) n++;
    }
    return n;
  };
  // Transposition: swap neighbours in a layer while that removes crossings with the layers
  // on both sides (catches what the averages miss).
  const idx = new Map<string, number>();
  const adj = new Map<string, [string[], string[]]>();
  for (const id of all) {
    const li = layer.get(id)!;
    const ns = neighbours(id);
    adj.set(id, [ns.filter((n) => layer.get(n) === li - 1), ns.filter((n) => layer.get(n) === li + 1)]);
  }
  /** Crossings between the lines of u and those of v when u is above v. */
  const pairCross = (u: string, v: string) => {
    let n = 0;
    for (let side = 0; side < 2; side++) {
      const a = adj.get(u)![side];
      const b = adj.get(v)![side];
      for (const x of a) {
        const ix = idx.get(x)!;
        for (const y of b) if (ix > idx.get(y)!) n++;
      }
    }
    return n;
  };
  const transpose = () => {
    layers.forEach((l) => l.forEach((id, i) => idx.set(id, i)));
    for (let round = 0; round < 4; round++) {
      let gained = false;
      for (const l of layers) {
        for (let i = 0; i + 1 < l.length; i++) {
          const u = l[i];
          const v = l[i + 1];
          if (pairCross(u, v) > pairCross(v, u)) {
            l[i] = v;
            l[i + 1] = u;
            idx.set(v, i);
            idx.set(u, i + 1);
            gained = true;
          }
        }
      }
      if (!gained) break;
    }
    layers.forEach(setRanks);
  };

  let best = layers.map((l) => [...l]);
  let bestCross = crossings();
  const sweeps = all.length > 600 ? 6 : 16;
  for (let iter = 0; iter < sweeps && bestCross > 0; iter++) {
    const downward = iter % 2 === 0;
    const seq = downward ? layers.keys() : [...layers.keys()].reverse().values();
    for (const li of seq) {
      const l = layers[li];
      const bary = new Map<string, number>();
      for (const id of l) {
        const ns = neighbours(id).filter((n) => (downward ? layer.get(n)! < li : layer.get(n)! > li));
        if (!ns.length) {
          bary.set(id, rank.get(id)!);
          continue;
        }
        const r = ns.map((n) => rank.get(n)!).sort((a, b) => a - b);
        const m = r.length >> 1;
        bary.set(id, r.length % 2 ? r[m] : (r[m - 1] + r[m]) / 2);
      }
      l.sort((a, b) => bary.get(a)! - bary.get(b)! || rank.get(a)! - rank.get(b)! || byId(a, b));
      setRanks(l);
    }
    const c = crossings();
    if (c < bestCross) {
      bestCross = c;
      best = layers.map((l) => [...l]);
    }
  }
  layers = best;
  transpose();
  layers.forEach(setRanks);

  // Columns: each layer, split when it is much taller than the component is wide.
  const area = ids.reduce((a, id) => a + (nodes.get(id)!.w + GAP_X) * (nodes.get(id)!.h + GAP_Y), 0);
  const maxColH = Math.max(900, Math.sqrt(area) * 1.1);
  const columns: string[][] = [];
  for (const l of layers) {
    const total = l.reduce((a, id) => a + size.get(id)!.h + GAP_Y, 0);
    const parts = Math.max(1, Math.ceil(total / maxColH));
    if (parts === 1) {
      columns.push(l);
      continue;
    }
    // Split by where the lines go: tables linked only to the left in the left part, those
    // linked to the right in the right part, so lines do not cross the other parts. Each part
    // keeps the layer's order.
    const lean = (id: string) => {
      const [left, right] = adj.get(id)!;
      return right.length - left.length;
    };
    const sorted = l.map((id, i) => ({ id, i, k: lean(id) })).sort((a, b) => a.k - b.k || a.i - b.i);
    const per = Math.ceil(l.length / parts);
    for (let p = 0; p < parts; p++) {
      const col = sorted
        .slice(p * per, (p + 1) * per)
        .sort((a, b) => a.i - b.i)
        .map((x) => x.id);
      if (col.length) columns.push(col);
    }
  }

  // Vertical positions: near the mean centre of neighbours already placed, without overlaps.
  // Gaps between columns grow with the lines that cross them (room to route them apart).
  const colOf = new Map<string, number>();
  columns.forEach((col, ci) => col.forEach((id) => colOf.set(id, ci)));
  const through = new Array<number>(columns.length).fill(0);
  for (const id of all) {
    for (const p of up.get(id)!) {
      const a = colOf.get(id)!;
      const b = colOf.get(p)!;
      for (let ci = Math.min(a, b); ci < Math.max(a, b); ci++) through[ci]++;
    }
  }
  const gapAfter = (ci: number) => Math.min(GAP_X_MAX, GAP_X + Math.max(0, through[ci] - 4) * 7);
  const pos = new Map<string, Point>();
  let x = 0;
  for (const [ci, col] of columns.entries()) {
    const width = Math.max(...col.map((id) => size.get(id)!.w));
    const want = col.map((id) => {
      const placed = neighbours(id).filter((n) => pos.has(n));
      if (placed.length === 0) return null;
      return placed.reduce((a, n) => a + pos.get(n)!.y + size.get(n)!.h / 2, 0) / placed.length - size.get(id)!.h / 2;
    });
    // Boxes that would overlap merge into a cluster placed at the mean of its members' wishes.
    type Cluster = { items: number[]; top: number; height: number; sum: number; cnt: number };
    const clusters: Cluster[] = [];
    col.forEach((id, i) => {
      const h = size.get(id)!.h;
      const d = want[i];
      const last = clusters[clusters.length - 1];
      const c: Cluster = { items: [i], top: 0, height: h, sum: d ?? 0, cnt: d === null ? 0 : 1 };
      c.top = c.cnt ? c.sum : last ? last.top + last.height + GAP_Y : 0;
      clusters.push(c);
      while (clusters.length > 1) {
        const prev = clusters[clusters.length - 2];
        const cur = clusters[clusters.length - 1];
        if (prev.top + prev.height + GAP_Y <= cur.top) break;
        const off = prev.height + GAP_Y;
        prev.sum += cur.sum - off * cur.cnt;
        prev.cnt += cur.cnt;
        prev.items.push(...cur.items);
        prev.height += GAP_Y + cur.height;
        if (prev.cnt) prev.top = prev.sum / prev.cnt;
        clusters.pop();
        const before = clusters[clusters.length - 2];
        if (before && !prev.cnt) prev.top = Math.max(prev.top, before.top + before.height + GAP_Y);
      }
    });
    for (const c of clusters) {
      let y = c.top;
      for (const i of c.items) {
        const id = col[i];
        pos.set(id, { x: x + (width - size.get(id)!.w) / 2, y });
        y += size.get(id)!.h + GAP_Y;
      }
    }
    x += width + gapAfter(ci);
  }
  for (const d of dummies) pos.delete(d);
  const minY = Math.min(...[...pos.values()].map((p) => p.y));
  let h = 0;
  for (const [id, p] of pos) {
    p.y -= minY;
    h = Math.max(h, p.y + size.get(id)!.h);
  }
  return { key: [...ids].sort(byId)[0], w: x - gapAfter(columns.length - 1), h, pos };
}

/** Lays out one group (schema): components, then single tables. */
function layoutGroup(nodes: LNode[], edges: LEdge[], all: Map<string, LNode>): Block {
  const ids = nodes.map((n) => n.id).sort(byId);
  const inGroup = new Set(ids);
  const local = edges.filter((e) => inGroup.has(e.from) && inGroup.has(e.to));
  // Union-find over the group's relations.
  const root = new Map<string, string>(ids.map((id) => [id, id]));
  const find = (a: string): string => {
    let r = a;
    while (root.get(r) !== r) r = root.get(r)!;
    root.set(a, r);
    return r;
  };
  const linked = new Set<string>();
  for (const e of local) {
    if (e.from === e.to) continue;
    linked.add(e.from);
    linked.add(e.to);
    const [a, b] = [find(e.from), find(e.to)].sort(byId);
    root.set(b, a);
  }
  const comps = new Map<string, string[]>();
  for (const id of ids) {
    const r = find(id);
    const l = comps.get(r);
    if (l) l.push(id);
    else comps.set(r, [id]);
  }
  const blocks: Block[] = [];
  const singles: Block[] = [];
  for (const members of comps.values()) {
    if (members.length === 1 && !linked.has(members[0])) {
      const n = all.get(members[0])!;
      singles.push({ key: n.id, w: n.w, h: n.h, pos: new Map([[n.id, { x: 0, y: 0 }]]) });
    } else {
      blocks.push(layoutComponent(members, all, local));
    }
  }
  blocks.sort((a, b) => b.pos.size - a.pos.size || byId(a.key, b.key));
  singles.sort((a, b) => byId(a.key, b.key));
  // Single tables share a grid below the components.
  const target = targetWidth([...blocks, ...singles], COMP_GAP, 1.5);
  const packed = shelfPack(blocks, COMP_GAP, target);
  const grid = shelfPack(singles, GAP_Y, Math.max(target, packed.w));
  const pos = packed.pos;
  const dy = blocks.length ? packed.h + COMP_GAP : 0;
  for (const [id, p] of grid.pos) pos.set(id, { x: p.x, y: p.y + dy });
  return { key: ids[0] ?? "", w: Math.max(packed.w, grid.w), h: dy + grid.h, pos };
}

/**
 * Positions of every node. Groups are laid out in `groupOrder` (then by name); with more
 * than one group each is framed (room for its label), see [`groupFrames`].
 */
export function layoutEr(nodes: LNode[], edges: LEdge[], groupOrder: string[] = []): LayoutResult {
  const all = new Map(nodes.map((n) => [n.id, n]));
  const groups = new Map<string, LNode[]>();
  for (const n of [...nodes].sort((a, b) => byId(a.id, b.id))) {
    const l = groups.get(n.group);
    if (l) l.push(n);
    else groups.set(n.group, [n]);
  }
  const rankOf = (g: string) => {
    const i = groupOrder.indexOf(g);
    return i < 0 ? groupOrder.length : i;
  };
  const names = [...groups.keys()].sort((a, b) => rankOf(a) - rankOf(b) || byId(a, b));
  const framed = names.length > 1;
  const blocks: Block[] = names.map((g) => {
    const b = layoutGroup(groups.get(g)!, edges, all);
    if (!framed) return b;
    const pos = new Map<string, Point>();
    for (const [id, p] of b.pos) pos.set(id, { x: p.x + GROUP_PAD, y: p.y + GROUP_PAD + GROUP_LABEL });
    return { key: g, w: b.w + GROUP_PAD * 2, h: b.h + GROUP_PAD * 2 + GROUP_LABEL, pos };
  });
  const packed = shelfPack(blocks, GROUP_GAP, targetWidth(blocks, GROUP_GAP, 1.4));
  return { pos: packed.pos, width: packed.w, height: packed.h };
}

/** Frames around the groups, from where their tables are now (dragged ones included). */
export function groupFrames(nodes: LNode[], pos: Map<string, Point>): { group: string; rect: Rect }[] {
  const by = new Map<string, Rect>();
  for (const n of nodes) {
    const p = pos.get(n.id);
    if (!p) continue;
    const r = by.get(n.group);
    if (!r) by.set(n.group, { x: p.x, y: p.y, w: n.w, h: n.h });
    else {
      const x2 = Math.max(r.x + r.w, p.x + n.w);
      const y2 = Math.max(r.y + r.h, p.y + n.h);
      r.x = Math.min(r.x, p.x);
      r.y = Math.min(r.y, p.y);
      r.w = x2 - r.x;
      r.h = y2 - r.y;
    }
  }
  if (by.size < 2) return [];
  return [...by.entries()]
    .sort((a, b) => byId(a[0], b[0]))
    .map(([group, r]) => ({
      group,
      rect: { x: r.x - GROUP_PAD, y: r.y - GROUP_PAD - GROUP_LABEL, w: r.w + GROUP_PAD * 2, h: r.h + GROUP_PAD * 2 + GROUP_LABEL },
    }));
}

/** Bounding box of the boxes (and frames). */
export function bounds(rects: Rect[]): Rect {
  if (rects.length === 0) return { x: 0, y: 0, w: 0, h: 0 };
  let x1 = Infinity;
  let y1 = Infinity;
  let x2 = -Infinity;
  let y2 = -Infinity;
  for (const r of rects) {
    x1 = Math.min(x1, r.x);
    y1 = Math.min(y1, r.y);
    x2 = Math.max(x2, r.x + r.w);
    y2 = Math.max(y2, r.y + r.h);
  }
  return { x: x1, y: y1, w: x2 - x1, h: y2 - y1 };
}
