import { describe, expect, it } from "vitest";

import {
  BOX_H,
  BOX_W,
  changeWords,
  compactRows,
  compareIssues,
  comparePlans,
  edgeWidth,
  estimateRatio,
  fitText,
  heatLevel,
  initialCollapsed,
  initialPlanView,
  issuesByNode,
  layoutPlan,
  misestimated,
  NAME_COL_MAX,
  NAME_COL_MIN,
  nameColumnWidth,
  type Plan,
  planFileName,
  planMs,
  planOutline,
  type PlanNode,
  planEdgeColor,
  planTableText,
  planTotal,
  ratioText,
  READABLE_K,
  rowsOut,
  savepointNote,
  selfShare,
  txSincePlan,
  visibleRows,
} from "./explain";

function node(id: number, p: Partial<PlanNode> = {}): PlanNode {
  return {
    id,
    parent: null,
    children: [],
    depth: 0,
    op: "Seq Scan",
    label: "全表扫描",
    kind: "fullScan",
    detail: null,
    role: null,
    relation: null,
    schema: null,
    alias: null,
    index: null,
    estRows: null,
    actRows: null,
    loops: null,
    estLoops: null,
    startupCost: null,
    totalCost: null,
    selfCost: null,
    timeMs: null,
    selfMs: null,
    buffers: null,
    filter: null,
    removedRows: null,
    conditions: [],
    tableRows: null,
    docsExamined: null,
    keysExamined: null,
    workersPlanned: null,
    workersLaunched: null,
    neverExecuted: false,
    spill: null,
    batches: null,
    filesort: false,
    tempTable: false,
    props: [],
    ...p,
  };
}

/** A plan from `[parent, node fields]` pairs; parents come before their children. */
function plan(specs: [number | null, Partial<PlanNode>][], p: Partial<Plan> = {}): Plan {
  const nodes: PlanNode[] = [];
  const roots: number[] = [];
  for (const [parent, fields] of specs) {
    const id = nodes.length;
    const depth = parent === null ? 0 : nodes[parent].depth + 1;
    nodes.push(node(id, { ...fields, parent, depth }));
    if (parent === null) roots.push(id);
    else nodes[parent].children.push(id);
  }
  return {
    kind: "postgres",
    mode: "analyze",
    format: "pgJson",
    nodes,
    roots,
    summary: {
      totalMs: null,
      planningMs: null,
      totalCost: null,
      rowsRead: null,
      rowsReadEstimated: false,
      rowsOut: null,
      docsExamined: null,
      keysExamined: null,
      indexes: [],
      fullScans: [],
      triggers: [],
      settings: [],
      jit: null,
    },
    issues: [],
    table: null,
    raw: "[]",
    bytecode: null,
    notes: [],
    statement: "select 1",
    explainSql: "EXPLAIN select 1",
    executed: null,
    stopped: false,
    serverVersion: "PostgreSQL 17",
    elapsedMs: 1,
    ...p,
  };
}

describe("numbers", () => {
  it("shortens rows for narrow columns", () => {
    expect(compactRows(0)).toBe("0");
    expect(compactRows(9999)).toBe("9,999");
    expect(compactRows(28_767)).toBe("2.9 万");
    expect(compactRows(120_000)).toBe("12 万");
    expect(compactRows(450_000_000)).toBe("4.5 亿");
    expect(compactRows(0.5)).toBe("0.5");
  });

  it("keeps sub-millisecond times readable", () => {
    expect(planMs(0)).toBe("0 ms");
    expect(planMs(0.012)).toBe("0.012 ms");
    expect(planMs(3.45)).toBe("3.5 ms");
    expect(planMs(125.4)).toBe("125 ms");
    expect(planMs(2350)).toBe("2.35 s");
    expect(planMs(192_000)).toBe("3 min 12 s");
  });
});

describe("estimates", () => {
  it("flags estimates off by 10× or more, either way", () => {
    expect(misestimated(node(0, { estRows: 1000, actRows: 28 }))).toBe(true);
    expect(misestimated(node(0, { estRows: 5, actRows: 4000 }))).toBe(true);
    expect(misestimated(node(0, { estRows: 100, actRows: 20 }))).toBe(false);
    // Below one row the ratio means nothing.
    expect(misestimated(node(0, { estRows: 1, actRows: 0 }))).toBe(false);
    // Nothing to compare without actuals, or when the node never ran.
    expect(misestimated(node(0, { estRows: 1000 }))).toBe(false);
    expect(misestimated(node(0, { estRows: 1000, actRows: 0, neverExecuted: true }))).toBe(false);
  });

  it("says which way the estimate missed", () => {
    expect(ratioText(estimateRatio(node(0, { estRows: 1000, actRows: 28 }))!)).toBe("少 35.7 倍");
    expect(ratioText(estimateRatio(node(0, { estRows: 2, actRows: 500 }))!)).toBe("多 250 倍");
  });

  it("counts rows over all loops", () => {
    expect(rowsOut(node(0, { actRows: 2.5, loops: 4 }))).toBe(10);
    expect(rowsOut(node(0, { estRows: 3, estLoops: 100 }))).toBe(300);
    expect(rowsOut(node(0))).toBeNull();
  });
});

describe("heat", () => {
  const p = plan([
    [null, { selfMs: 10, timeMs: 100 }],
    [0, { selfMs: 60, timeMs: 90 }],
    [1, { selfMs: 30, timeMs: 30 }],
  ]);

  it("measures shares of the statement's time", () => {
    expect(planTotal(p)).toEqual({ by: "time", value: 100 });
    expect(selfShare(p, p.nodes[1])).toBeCloseTo(0.6);
    expect(heatLevel(selfShare(p, p.nodes[1]))).toBe(4);
    expect(heatLevel(selfShare(p, p.nodes[2]))).toBe(3);
    expect(heatLevel(selfShare(p, p.nodes[0]))).toBe(1);
    expect(heatLevel(0.02)).toBe(0);
  });

  it("falls back to cost for estimates", () => {
    const e = plan([[null, { selfCost: 40, totalCost: 100 }], [0, { selfCost: 60, totalCost: 60 }]], { mode: "estimate" });
    expect(planTotal(e)).toEqual({ by: "cost", value: 100 });
    expect(selfShare(e, e.nodes[1])).toBeCloseTo(0.6);
  });
});

describe("tree rows", () => {
  const p = plan([
    [null, { label: "哈希连接" }], // 0
    [0, { label: "全表扫描", relation: "orders" }], // 1
    [0, { label: "哈希" }], // 2
    [2, { label: "索引扫描", relation: "users" }], // 3
  ]);

  it("lists nodes top to bottom and skips collapsed children", () => {
    expect(visibleRows(p, new Set()).map((r) => r.id)).toEqual([0, 1, 2, 3]);
    expect(visibleRows(p, new Set([2])).map((r) => r.id)).toEqual([0, 1, 2]);
    expect(visibleRows(p, new Set([0])).map((r) => r.id)).toEqual([0]);
    const rows = visibleRows(p, new Set());
    expect(rows[2]).toMatchObject({ depth: 1, hasChildren: true, last: true });
  });

  it("writes the plan as indented text", () => {
    expect(planOutline(p).split("\n")).toEqual([
      "哈希连接 (Seq Scan)",
      "  全表扫描 (Seq Scan) orders",
      "  哈希 (Seq Scan)",
      "    索引扫描 (Seq Scan) users",
    ]);
  });

  it("folds big plans below a few levels but keeps the way to problems open", () => {
    // A chain 0 → 1 → … → 299.
    const specs: [number | null, Partial<PlanNode>][] = [[null, {}]];
    for (let i = 1; i < 300; i++) specs.push([i - 1, {}]);
    const deep = plan(specs, {
      issues: [{ kind: "fullScan", severity: "critical", node: 250, title: "x", detail: "", advice: null, index: null }],
    });
    expect(initialCollapsed(deep).size).toBe(0);
    const big = plan([[null, {}], ...Array.from({ length: 300 }, (_, i) => [i === 0 ? 0 : i, {}] as [number, Partial<PlanNode>])]);
    expect(initialCollapsed(big).size).toBe(1);
    expect(initialCollapsed(plan([[null, {}], [0, {}]])).size).toBe(0);
  });

  it("is quick on thousands of nodes", () => {
    const specs: [number | null, Partial<PlanNode>][] = [[null, {}]];
    for (let i = 1; i < 5000; i++) specs.push([Math.floor((i - 1) / 3), {}]);
    const big = plan(specs);
    const t = performance.now();
    for (let i = 0; i < 20; i++) visibleRows(big, new Set());
    expect(visibleRows(big, new Set())).toHaveLength(5000);
    expect(performance.now() - t).toBeLessThan(500);
  });

  it("groups issues per node, worst first", () => {
    const withIssues = plan([[null, {}]], {
      issues: [
        { kind: "misestimate", severity: "warning", node: 0, title: "a", detail: "", advice: null, index: null },
        { kind: "fullScan", severity: "critical", node: 0, title: "b", detail: "", advice: null, index: null },
        { kind: "manyLoops", severity: "info", node: null, title: "c", detail: "", advice: null, index: null },
      ],
    });
    expect(issuesByNode(withIssues).get(0)?.map((i) => i.title)).toEqual(["b", "a"]);
  });
});

describe("comparing plans", () => {
  const before = plan(
    [
      [null, { label: "排序", kind: "sort", op: "Sort" }],
      [0, { label: "全表扫描", relation: "orders", actRows: 30, removedRows: 28_000, loops: 1 }],
    ],
    { summary: { ...plan([]).summary, totalMs: 40, totalCost: 900, rowsRead: 28_030 } },
  );
  const after = plan(
    [[null, { label: "索引扫描", kind: "indexScan", op: "Index Scan", relation: "orders", index: "orders_status_idx", actRows: 30, loops: 1 }]],
    { summary: { ...plan([]).summary, totalMs: 0.5, totalCost: 12, rowsRead: 30 } },
  );

  it("lines up totals, table access and operations", () => {
    const d = comparePlans(before, after);
    expect(d.metrics.map((m) => m.label)).toEqual(["总耗时", "代价", "读取的行"]);
    expect(d.access).toEqual([
      { table: "orders", before: "全表扫描", after: "索引扫描（orders_status_idx）", beforeRows: 28_030, afterRows: 30, changed: true },
    ]);
    expect(d.removed).toEqual(["排序"]);
    expect(d.added).toEqual([]);
  });

  it("matches problems by kind and table, not by their numbers", () => {
    const issue = (kind: string, node: number | null, title: string) =>
      ({ kind, severity: "warning", node, title, detail: "", advice: null, index: null }) as Plan["issues"][number];
    const old = plan(
      [
        [null, { label: "哈希连接", kind: "join", op: "Hash Join" }],
        [0, { label: "并行全表扫描", op: "Parallel Seq Scan", relation: "orders" }],
        [0, { label: "全表扫描", relation: "customers" }],
      ],
      {
        issues: [
          issue("fullScan", 1, "全表扫描 orders（300,000 行）"),
          issue("misestimate", 0, "哈希连接：估计 9 行，实际 1,500 行"),
          issue("misestimate", 2, "全表扫描：估计 50 行，实际 1,000 行"),
        ],
      },
    );
    const now = plan(
      [
        [null, { label: "哈希连接", kind: "join", op: "Hash Join" }],
        [0, { label: "位图回表扫描", kind: "indexScan", op: "Bitmap Heap Scan", relation: "orders" }],
        [0, { label: "全表扫描", relation: "customers" }],
      ],
      {
        issues: [
          issue("misestimate", 0, "哈希连接：估计 15 行，实际 3,000 行"),
          issue("misestimate", 2, "全表扫描：估计 50 行，实际 1,000 行"),
          issue("misestimate", 1, "位图回表扫描：估计 6 行，实际 6,000 行"),
        ],
      },
    );
    const d = compareIssues(old, now);
    expect(d.solved.map((i) => i.title)).toEqual(["全表扫描 orders（300,000 行）"]);
    expect(d.added.map((i) => i.title)).toEqual(["位图回表扫描：估计 6 行，实际 6,000 行"]);
    expect(d.kept).toBe(2);
  });

  it("describes changes of lower-is-better numbers", () => {
    expect(changeWords(40, 0.5)).toEqual({ text: "少了 80 倍", tone: "better" });
    expect(changeWords(100, 75)).toEqual({ text: "少了 25%", tone: "better" });
    expect(changeWords(100, 140)).toEqual({ text: "多了 40%", tone: "worse" });
    expect(changeWords(10, 10)).toEqual({ text: "相同", tone: "same" });
    expect(changeWords(null, 3)).toBeNull();
  });
});

describe("graph", () => {
  it("never overlaps boxes and centers parents over children", () => {
    const p = plan([
      [null, {}], // 0
      [0, {}], // 1
      [0, {}], // 2
      [1, {}], // 3
      [1, {}], // 4
      [1, {}], // 5
      [2, {}], // 6
      [null, {}], // 7: a second root
    ]);
    const { boxes, edges, width, height } = layoutPlan(p);
    expect(boxes).toHaveLength(8);
    expect(edges).toHaveLength(6);
    const at = new Map(boxes.map((b) => [b.id, b]));
    for (const a of boxes) {
      for (const b of boxes) {
        if (a.id >= b.id || a.y !== b.y) continue;
        expect(Math.abs(a.x - b.x)).toBeGreaterThanOrEqual(BOX_W);
      }
    }
    expect(at.get(1)!.x).toBe(at.get(4)!.x);
    expect(at.get(0)!.y).toBe(0);
    expect(at.get(3)!.y).toBeGreaterThan(at.get(1)!.y + BOX_H);
    expect(Math.max(...boxes.map((b) => b.x + BOX_W))).toBeLessThanOrEqual(width);
    expect(Math.max(...boxes.map((b) => b.y + BOX_H))).toBe(height);
  });

  it("thickens arrows with rows", () => {
    expect(edgeWidth(null, 1000)).toBe(1);
    expect(edgeWidth(1000, 1000)).toBe(9);
    expect(edgeWidth(10, 1000)).toBeLessThan(edgeWidth(100, 1000));
  });

  it("cuts long labels", () => {
    expect(fitText("Index Scan", 20)).toBe("Index Scan");
    expect(fitText("Index Only Scan using orders_customer_id_idx", 20).endsWith("…")).toBe(true);
    expect(fitText("全表扫描全表扫描全表扫描全表扫描", 10).length).toBeLessThan(8);
  });
});

describe("files", () => {
  it("names the saved plan after its first table and time", () => {
    const p = plan([[null, { relation: "orders" }]], { raw: '[{"Plan": {}}]' });
    expect(planFileName(p, new Date(2026, 11, 10, 14, 3).getTime())).toBe("plan-orders-20261210-1403.json");
    expect(planFileName({ ...p, raw: "-> Table scan on o" }, new Date(2026, 0, 2, 3, 4).getTime())).toBe("plan-orders-20260102-0304.txt");
  });
});

describe("fixes", () => {
  it("starts the graph readable in a short pane, whole when it fits", () => {
    // Ten levels deep, three boxes wide: 1036 × 676.
    const deep = { width: 3 * 224 - 24, height: 10 * 104 - 44 };
    // A short pane (the editor takes most of the tab): the root at the top, readable.
    const v = initialPlanView(deep, deep.width / 2, 1000, 200);
    expect(v.k).toBe(1);
    expect(v.y).toBe(24);
    expect(v.x).toBe((1000 - deep.width) / 2);
    // The same pane used to fit everything at about 15 %.
    expect(Math.min(1, (1000 - 48) / deep.width, (200 - 48) / deep.height)).toBeLessThan(0.2);
    // Wide and deep: readable, centred on the root, never past the plan's edges.
    const wide = { width: 4000, height: 2000 };
    const w = initialPlanView(wide, 3900, 1000, 300);
    expect(w.k).toBe(READABLE_K);
    expect(w.x).toBe(1000 - 24 - 4000 * READABLE_K);
    const mid = initialPlanView(wide, 2000, 1000, 300);
    expect(mid.x).toBe(500 - 2000 * READABLE_K);
    // Room enough: the whole plan, centred, as before.
    const small = { width: 424, height: 268 };
    const f = initialPlanView(small, 212, 1000, 600);
    expect(f).toEqual({ k: 1, x: (1000 - 424) / 2, y: (600 - 268) / 2 });
  });

  it("draws arrows darker in the light theme", () => {
    expect(planEdgeColor(false, "light")).not.toBe("var(--border-strong)");
    expect(planEdgeColor(false, "dark")).toBe("var(--border-strong)");
    expect(planEdgeColor(true, "light")).toBe("var(--primary)");
  });

  it("sizes the operation column to the plan", () => {
    const shallow = plan([[null, { label: "Seq Scan", relation: "t" }]]);
    expect(nameColumnWidth(shallow)).toBe(NAME_COL_MIN);
    const specs: [number | null, Partial<PlanNode>][] = [[null, { label: "Nested Loop" }]];
    for (let i = 1; i < 12; i++) specs.push([i - 1, { label: "Nested Loop Left Join" }]);
    specs.push([11, { label: "Index Only Scan", relation: "order_line_items_archive", alias: "li", index: "order_line_items_archive_order_id_idx" }]);
    const deep = nameColumnWidth(plan(specs));
    // Indent 12 × 14 px, the label, the table and the index all fit.
    expect(deep).toBeGreaterThan(12 * 14 + 400);
    expect(deep).toBeLessThanOrEqual(NAME_COL_MAX);
  });

  it("counts the icon, operator and chips a row draws after the name", () => {
    const specs: [number | null, Partial<PlanNode>][] = [[null, { label: "限制行数", op: "Limit" }]];
    for (let i = 1; i < 6; i++) specs.push([i - 1, { label: "哈希连接", op: "Hash Join", relation: null }]);
    specs.push([5, { label: "全表扫描", op: "Seq Scan", relation: "order_items", alias: "oi" }]);
    const p = plan(specs);
    const bare = nameColumnWidth(p);
    const full = nameColumnWidth(p, { chips: (n) => (n.relation ? ["过滤掉 500 行"] : []), flagged: (n) => !!n.relation });
    // Icon (20) and chip (≈ 80) on the deepest row.
    expect(full - bare).toBeGreaterThan(90);
  });

  it("says when the transaction has ended since the plan", () => {
    const at = 1000;
    const open = { status: "active" as const, startedAt: 500 };
    expect(txSincePlan(at, open, null)).toBe("open");
    expect(txSincePlan(at, { status: "idle", startedAt: null }, { kind: "rolledBack", at: 2000 })).toBe("rolledBack");
    expect(txSincePlan(at, { status: "idle", startedAt: null }, { kind: "committed", at: 2000 })).toBe("committed");
    // A notice from before the plan is about an earlier transaction.
    expect(txSincePlan(at, open, { kind: "rolledBack", at: 400 })).toBe("open");
    // Ended by a ROLLBACK typed in the editor; or a new transaction since.
    expect(txSincePlan(at, { status: "idle", startedAt: null }, null)).toBe("ended");
    expect(txSincePlan(at, { status: "active", startedAt: 3000 }, null)).toBe("ended");
    expect(savepointNote(true, "open")).toContain("事务也还开着");
    expect(savepointNote(true, "rolledBack")).toContain("整个事务已回滚");
    expect(savepointNote(true, "rolledBack")).not.toContain("还开着");
    expect(savepointNote(false, "committed")).toContain("已提交");
  });

  it("copies bytecode as tab-separated text", () => {
    const text = planTableText({
      columns: ["addr", "opcode", "p4", "comment"],
      rows: [
        ["0", "Init", null, "Start at 8"],
        ["1", "OpenRead", "k(2,,)", "multi\nline\tcell"],
      ],
    });
    expect(text.split("\n")).toEqual(["addr\topcode\tp4\tcomment", "0\tInit\tNULL\tStart at 8", "1\tOpenRead\tk(2,,)\tmulti line cell"]);
  });
});
