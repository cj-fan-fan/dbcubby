import { describe, expect, it } from "vitest";

import { layoutEr, type LEdge, type LNode } from "./erLayout";
import { assignPorts, countCrossings, type RBox, type REdge, Router, routeAll, routeMid, routePath, segmentHitsBox, simplify, STUB } from "./erRoute";

const ROW = 20;

/** Deterministic pseudo-random numbers. */
function rng(seed: number) {
  let s = seed >>> 0;
  return () => {
    s = (s * 1664525 + 1013904223) >>> 0;
    return s / 2 ** 32;
  };
}

/** A schema like the generated walkthrough database: tables with id + n FK rows. */
function graph(tables: number, relations: number, seed = 7) {
  const rand = rng(seed);
  const pairs: [number, number][] = [];
  const seen = new Set<string>();
  while (pairs.length < relations) {
    const c = 5 + Math.floor(rand() * (tables - 5));
    const p = rand() < 0.85 ? Math.floor(rand() * c) : Math.floor(rand() * tables);
    if (p === c || seen.has(`${c}-${p}`)) continue;
    seen.add(`${c}-${p}`);
    pairs.push([c, p]);
  }
  const fkRows = new Map<number, number>();
  const edges: { id: string; from: number; fromRow: number; to: number }[] = [];
  pairs.forEach(([c, p], i) => {
    const row = 3 + (fkRows.get(c) ?? 0);
    fkRows.set(c, row - 2);
    edges.push({ id: `r${i}`, from: c, fromRow: row, to: p });
  });
  const nodes: LNode[] = Array.from({ length: tables }, (_, i) => ({ id: `t${String(i).padStart(3, "0")}`, group: "", w: 170 + (i % 4) * 15, h: 36 + (3 + (fkRows.get(i) ?? 0)) * ROW }));
  return { nodes, edges };
}

export function scene(tables: number, relations: number, seed = 7) {
  const { nodes, edges } = graph(tables, relations, seed);
  const lay = layoutEr(nodes, edges.map((e) => ({ from: nodes[e.from].id, to: nodes[e.to].id }) as LEdge));
  const boxes: RBox[] = nodes.map((n) => ({ id: n.id, ...lay.pos.get(n.id)!, w: n.w, h: n.h }));
  const by = new Map(boxes.map((b) => [b.id, b]));
  const redges: REdge[] = edges.map((e) => {
    const f = by.get(nodes[e.from].id)!;
    const t = by.get(nodes[e.to].id)!;
    return { id: e.id, from: { box: f.id, y: f.y + 33 + e.fromRow * ROW + ROW / 2, span: ROW - 4 }, to: { box: t.id, y: t.y + 33 + ROW / 2, span: ROW - 4 } };
  });
  return { boxes, edges: redges };
}

function expectClear(boxes: RBox[], routes: ReturnType<typeof routeAll>) {
  for (const [id, r] of routes) {
    expect(r.fallback, `${id} found a path`).toBe(false);
    for (let k = 0; k + 1 < r.pts.length; k++) {
      const a = r.pts[k];
      const b = r.pts[k + 1];
      expect(Math.abs(a.x - b.x) < 0.01 || Math.abs(a.y - b.y) < 0.01, `${id} is orthogonal`).toBe(true);
      for (const box of boxes) {
        if (segmentHitsBox(a, b, box)) throw new Error(`${id} segment ${k} (${a.x},${a.y})→(${b.x},${b.y}) runs through ${box.id}`);
      }
    }
  }
}

describe("orthogonal routing", () => {
  it("goes round a box in the way", () => {
    const boxes: RBox[] = [
      { id: "a", x: 0, y: 0, w: 150, h: 100 },
      { id: "wall", x: 300, y: -200, w: 150, h: 500 },
      { id: "b", x: 600, y: 0, w: 150, h: 100 },
    ];
    const routes = routeAll(boxes, [{ id: "e", from: { box: "a", y: 50, span: 16 }, to: { box: "b", y: 50, span: 16 } }]);
    expectClear(boxes, routes);
    const r = routes.get("e")!;
    // Leaves a to the right, enters b from the left, and goes over or under the wall.
    expect(r.pts[0]).toEqual({ x: 150, y: 50 });
    expect(r.pts[r.pts.length - 1]).toEqual({ x: 600, y: 50 });
    expect(r.pts.some((p) => p.y < -200 || p.y > 300)).toBe(true);
    expect(r.pts.length).toBe(6);
  });

  it("draws a straight line when nothing is in the way", () => {
    const boxes: RBox[] = [
      { id: "a", x: 0, y: 0, w: 150, h: 100 },
      { id: "b", x: 400, y: 0, w: 150, h: 100 },
    ];
    const r = routeAll(boxes, [{ id: "e", from: { box: "a", y: 40, span: 16 }, to: { box: "b", y: 40, span: 16 } }]).get("e")!;
    expect(r.pts).toEqual([
      { x: 150, y: 40 },
      { x: 400, y: 40 },
    ]);
  });

  it("goes straight across a narrow gap between facing boxes", () => {
    const boxes: RBox[] = [
      { id: "a", x: 0, y: 0, w: 150, h: 120 },
      { id: "b", x: 190, y: 0, w: 150, h: 120 },
    ];
    const r = routeAll(boxes, [{ id: "e", from: { box: "a", y: 60, span: 16 }, to: { box: "b", y: 40, span: 16 } }]).get("e")!;
    expect(r.fromDir).toBe(1);
    expect(r.toDir).toBe(-1);
    expect(r.pts).toEqual([
      { x: 150, y: 60 },
      { x: 170, y: 60 },
      { x: 170, y: 40 },
      { x: 190, y: 40 },
    ]);
  });

  it("routes a self reference as a loop on the right", () => {
    const boxes: RBox[] = [{ id: "a", x: 0, y: 0, w: 150, h: 120 }];
    const r = routeAll(boxes, [{ id: "e", from: { box: "a", y: 90, span: 16 }, to: { box: "a", y: 50, span: 16 } }]).get("e")!;
    expect(r.fromDir).toBe(1);
    expect(r.toDir).toBe(1);
    expectClear(boxes, new Map([["e", r]]));
    expect(Math.max(...r.pts.map((p) => p.x))).toBeGreaterThanOrEqual(150 + STUB - 6);
  });

  it("never runs through a box on generated diagrams", () => {
    for (const seed of [1, 2, 3, 7]) {
      const { boxes, edges } = scene(40, 60, seed);
      expectClear(boxes, routeAll(boxes, edges));
    }
  });

  it("spreads lines that meet the same side and row of a box", () => {
    // Five tables on the right all reference parent.id.
    const boxes: RBox[] = [{ id: "parent", x: 0, y: 200, w: 160, h: 80 }];
    const edges: REdge[] = [];
    for (let i = 0; i < 5; i++) {
      boxes.push({ id: `c${i}`, x: 500, y: i * 120, w: 160, h: 80 });
      edges.push({ id: `e${i}`, from: { box: `c${i}`, y: i * 120 + 45, span: 16 }, to: { box: "parent", y: 245, span: 16 } });
    }
    const ports = assignPorts(new Map(boxes.map((b) => [b.id, b])), edges);
    const ys = edges.map((e) => ports.get(e.id)!.q.y);
    expect(new Set(ys).size).toBe(5);
    // Ordered like their other ends (top to bottom), inside the row.
    expect([...ys].sort((a, b) => a - b)).toEqual(ys);
    expect(Math.min(...ys)).toBeGreaterThanOrEqual(245 - 8);
    expect(Math.max(...ys)).toBeLessThanOrEqual(245 + 8);
    const routes = routeAll(boxes, edges);
    expectClear(boxes, routes);
    // Their vertical runs are apart, and they do not cross each other.
    const verticals = [...routes.values()].map((r) => r.pts.find((p, k) => k > 0 && Math.abs(p.x - r.pts[k - 1].x) < 0.01)?.x).filter((x) => x !== undefined);
    expect(new Set(verticals.map((x) => Math.round(x! * 10))).size).toBe(verticals.length);
    expect(countCrossings([...routes.values()].map((r) => r.pts))).toBe(0);
  });

  it("keeps parallel lines in one channel apart", () => {
    // Two pairs of boxes whose lines share the gap between the columns.
    const boxes: RBox[] = [
      { id: "a1", x: 0, y: 0, w: 150, h: 60 },
      { id: "a2", x: 0, y: 300, w: 150, h: 60 },
      { id: "b1", x: 400, y: 300, w: 150, h: 60 },
      { id: "b2", x: 400, y: 0, w: 150, h: 60 },
    ];
    const edges: REdge[] = [
      { id: "x", from: { box: "a1", y: 30, span: 16 }, to: { box: "b1", y: 330, span: 16 } },
      { id: "y", from: { box: "a2", y: 330, span: 16 }, to: { box: "b2", y: 30, span: 16 } },
    ];
    const routes = routeAll(boxes, edges);
    expectClear(boxes, routes);
    const vx = [...routes.values()].map((r) => r.pts[1].x);
    expect(Math.abs(vx[0] - vx[1])).toBeGreaterThanOrEqual(4);
  });

  it("re-routes only what a drag touches, and stays clear", () => {
    const { boxes, edges } = scene(60, 90, 3);
    const router = new Router();
    router.route(boxes, edges, true);
    expect(router.stats.routed).toBe(90);
    // Move one box a little: only its lines and those it now covers are routed again.
    const moved = boxes.map((b, i) => (i === 20 ? { ...b, x: b.x + 15, y: b.y + 10 } : b));
    const routes = router.route(moved, edges);
    expect(router.stats.routed).toBeLessThan(30);
    expectClear(moved, routes);
    // Nothing moved: nothing is routed.
    router.route(moved, edges);
    expect(router.stats.routed).toBe(0);
  });

  it("100 tables and 150 relations: full routing and drag frames are fast", () => {
    const { boxes, edges } = scene(100, 150, 7);
    const router = new Router();
    const t0 = performance.now();
    const routes = router.route(boxes, edges, true);
    const full = performance.now() - t0;
    expectClear(boxes, routes);
    // A drag: 60 frames moving one well-connected box across the diagram.
    const degree = new Map<string, number>();
    for (const e of edges) for (const b of [e.from.box, e.to.box]) degree.set(b, (degree.get(b) ?? 0) + 1);
    const busiest = [...degree.entries()].sort((a, b) => b[1] - a[1])[0][0];
    const idx = boxes.findIndex((b) => b.id === busiest);
    const frames: number[] = [];
    let cur = boxes;
    for (let f = 1; f <= 60; f++) {
      cur = cur.map((b, i) => (i === idx ? { ...b, x: boxes[idx].x + f * 9, y: boxes[idx].y + f * 4 } : b));
      const edgesNow = edges.map((e) => {
        const shift = (end: REdge["from"]) => (end.box === busiest ? { ...end, y: end.y + f * 4 } : end);
        return { ...e, from: shift(e.from), to: shift(e.to) };
      });
      const s = performance.now();
      router.route(cur, edgesNow);
      frames.push(performance.now() - s);
    }
    frames.sort((a, b) => a - b);
    const median = frames[30];
    const p95 = frames[56];
    console.log(
      `routing 100 tables / 150 relations: full ${full.toFixed(1)} ms, drag frame median ${median.toFixed(2)} ms, p95 ${p95.toFixed(2)} ms, max ${frames[59].toFixed(2)} ms; crossings ${countCrossings([...routes.values()].map((r) => r.pts))}`,
    );
    expect(full).toBeLessThan(400);
    expect(median).toBeLessThan(16);
  });
});

/** Layout time and crossings of the routed lines, summed over a few generated schemas. */
function crossingStats(tables: number, relations: number, seeds: number[]) {
  let crossings = 0;
  let layoutMs = 0;
  let routeMs = 0;
  for (const seed of seeds) {
    const { nodes, edges } = graph(tables, relations, seed);
    const ledges = edges.map((e) => ({ from: nodes[e.from].id, to: nodes[e.to].id }) as LEdge);
    layoutEr(nodes, ledges); // warm-up
    const t0 = performance.now();
    layoutEr(nodes, ledges);
    layoutMs += performance.now() - t0;
    const { boxes, edges: redges } = scene(tables, relations, seed);
    const t1 = performance.now();
    const routes = routeAll(boxes, redges);
    routeMs += performance.now() - t1;
    crossings += countCrossings([...routes.values()].map((r) => r.pts));
  }
  const n = seeds.length;
  return { crossings: crossings / n, layoutMs: layoutMs / n, routeMs: routeMs / n };
}

describe("crossings on larger schemas", () => {
  // Before 1.2.0 (no layer balancing, barycenter only, layers split in order): 243 and 6415
  // crossings on average; layout 0.8 and 3.2 ms.
  it("50 and 200 tables: few crossings, quick layout", () => {
    const seeds = [1, 2, 3, 4, 5, 6, 7, 8];
    for (const [tables, relations, most] of [
      [50, 70, 215],
      [200, 300, 3600],
    ]) {
      const s = crossingStats(tables, relations, seeds);
      expect(s.crossings).toBeLessThan(most);
      expect(s.layoutMs).toBeLessThan(tables === 50 ? 20 : 60);
      console.log(
        `ER ${tables} tables / ${relations} relations (mean of ${seeds.length}): crossings ${s.crossings.toFixed(1)}, layout ${s.layoutMs.toFixed(1)} ms, routing ${s.routeMs.toFixed(1)} ms`,
      );
    }
  });
});

describe("route helpers", () => {
  it("simplifies straight runs and repeated points", () => {
    expect(
      simplify([
        { x: 0, y: 0 },
        { x: 10, y: 0 },
        { x: 10, y: 0 },
        { x: 20, y: 0 },
        { x: 20, y: 30 },
      ]),
    ).toEqual([
      { x: 0, y: 0 },
      { x: 20, y: 0 },
      { x: 20, y: 30 },
    ]);
  });

  it("rounds corners and finds the middle", () => {
    const pts = [
      { x: 0, y: 0 },
      { x: 40, y: 0 },
      { x: 40, y: 40 },
    ];
    expect(routePath(pts)).toBe("M0,0L34,0Q40,0 40,6L40,40");
    expect(routeMid(pts)).toEqual({ x: 40, y: 0 });
  });
});
