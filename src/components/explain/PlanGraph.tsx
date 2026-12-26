// The plan as boxes and arrows (rows flow upward; thicker arrows carry more rows). Scroll or
// drag to pan, pinch or ⌘ + scroll to zoom. Clicking a box selects the node in the tree too.
// Loaded on its own the first time the graph is shown.
import { Maximize2, Minus, Plus } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";

import { Button } from "@/components/ui/button";
import {
  BOX_H,
  BOX_W,
  compactRows,
  edgeWidth,
  fitText,
  heatLevel,
  initialPlanView,
  issuesByNode,
  layoutPlan,
  misestimated,
  type Plan,
  type PlanNode,
  planCost,
  planEdgeColor,
  planMs,
  selfShare,
} from "@/lib/explain";
import { useColorScheme } from "@/hooks/useColorScheme";
import { cn } from "@/lib/utils";

import { worst } from "./bits";
import { tr } from "@/i18n";

type View = { x: number; y: number; k: number };

const MIN_K = 0.08;
const MAX_K = 2.5;
const KIND_FILL: Record<string, string> = {
  fullScan: "var(--destructive)",
  fullIndexScan: "var(--warning)",
  indexScan: "var(--success)",
  indexOnlyScan: "var(--success)",
  join: "var(--primary)",
  sort: "#a855f7",
  aggregate: "#a855f7",
  hash: "#a855f7",
  materialize: "#a855f7",
  modify: "var(--heat-2)",
};
const HEAT = ["", "var(--heat-1)", "var(--heat-2)", "var(--heat-3)", "var(--heat-4)"];

function secondLine(n: PlanNode): string {
  const rel = n.relation;
  if (rel && n.index) return `${rel} · ${n.index}`;
  return rel ?? n.index ?? (n.op !== n.label ? n.op : (n.detail ?? ""));
}

function thirdLine(plan: Plan, n: PlanNode): string {
  if (n.neverExecuted) return tr("conn.notRun");
  const parts: string[] = [];
  if (n.actRows !== null) parts.push(tr("explain.compactrowsActrows", { estimated: n.estRows !== null ? `${compactRows(n.estRows)}→` : "", actRows: compactRows(n.actRows) }));
  else if (n.estRows !== null) parts.push(tr("explain.aboutRows", { estRows: compactRows(n.estRows) }));
  if ((n.loops ?? 1) > 1) parts.push(`×${compactRows(n.loops!)}`);
  if (n.selfMs !== null && plan.mode === "analyze") parts.push(planMs(n.selfMs));
  else if (n.totalCost !== null) parts.push(tr("explain.costValue", { totalCost: planCost(n.totalCost) }));
  if (n.docsExamined !== null) parts.push(tr("explain.docsExamined", { docsExamined: compactRows(n.docsExamined) }));
  return parts.join(" · ");
}

export function PlanGraph({ plan, selected, onSelect }: { plan: Plan; selected: number | null; onSelect: (id: number | null) => void }) {
  const layout = useMemo(() => layoutPlan(plan), [plan]);
  const issues = useMemo(() => issuesByNode(plan), [plan]);
  const byId = useMemo(() => new Map(layout.boxes.map((b) => [b.id, b])), [layout]);
  const maxRows = useMemo(() => Math.max(0, ...layout.edges.map((e) => e.rows ?? 0)), [layout]);
  const host = useRef<HTMLDivElement>(null);
  const scheme = useColorScheme();
  const [view, setView] = useState<View>({ x: 0, y: 0, k: 1 });
  const viewRef = useRef(view);
  viewRef.current = view;

  const fit = useCallback(() => {
    const el = host.current;
    if (!el) return;
    const w = el.clientWidth;
    const h = el.clientHeight;
    const k = Math.max(MIN_K, Math.min(1, (w - 48) / layout.width, (h - 48) / layout.height));
    setView({ k, x: (w - layout.width * k) / 2, y: Math.max(24, (h - layout.height * k) / 2) });
  }, [layout]);

  // First view: readable even in a short pane (适应窗口 still shows everything).
  useLayoutEffect(() => {
    const el = host.current;
    if (!el) return;
    const root = byId.get(plan.roots[0]);
    setView(initialPlanView(layout, root ? root.x + BOX_W / 2 : layout.width / 2, el.clientWidth, el.clientHeight));
  }, [layout, byId, plan.roots]);

  const zoomAt = (factor: number, cx: number, cy: number) =>
    setView((v) => {
      const k = Math.max(MIN_K, Math.min(MAX_K, v.k * factor));
      const f = k / v.k;
      return { k, x: cx - (cx - v.x) * f, y: cy - (cy - v.y) * f };
    });

  // Wheel: pan; pinch (ctrlKey) or ⌘ + wheel: zoom around the pointer. Non-passive to keep
  // the page from scrolling.
  useEffect(() => {
    const el = host.current;
    if (!el) return;
    const onWheel = (e: WheelEvent) => {
      e.preventDefault();
      const r = el.getBoundingClientRect();
      if (e.ctrlKey || e.metaKey) zoomAt(Math.exp(-e.deltaY * 0.01), e.clientX - r.left, e.clientY - r.top);
      else setView((v) => ({ ...v, x: v.x - e.deltaX, y: v.y - e.deltaY }));
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, []);

  // A node picked elsewhere: bring it into view when it is outside.
  useEffect(() => {
    if (selected === null) return;
    const b = byId.get(selected);
    const el = host.current;
    if (!b || !el) return;
    const v = viewRef.current;
    const left = b.x * v.k + v.x;
    const top = b.y * v.k + v.y;
    const inside = left >= 0 && top >= 0 && left + BOX_W * v.k <= el.clientWidth && top + BOX_H * v.k <= el.clientHeight;
    if (!inside) {
      setView({ ...v, x: el.clientWidth / 2 - (b.x + BOX_W / 2) * v.k, y: el.clientHeight / 2 - (b.y + BOX_H / 2) * v.k });
    }
  }, [selected, byId]);

  // Drag to pan; a press that does not move is a click.
  const drag = useRef<{ x: number; y: number; vx: number; vy: number; moved: boolean; node: number | null } | null>(null);
  const onPointerDown = (e: React.PointerEvent) => {
    if (e.button !== 0) return;
    // Captured events all target the host: note the box pressed now.
    const box = (e.target as Element).closest("[data-node]");
    drag.current = { x: e.clientX, y: e.clientY, vx: view.x, vy: view.y, moved: false, node: box ? Number(box.getAttribute("data-node")) : null };
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
  };
  const onPointerMove = (e: React.PointerEvent) => {
    const d = drag.current;
    if (!d) return;
    const dx = e.clientX - d.x;
    const dy = e.clientY - d.y;
    if (!d.moved && Math.abs(dx) + Math.abs(dy) < 4) return;
    d.moved = true;
    setView((v) => ({ ...v, x: d.vx + dx, y: d.vy + dy }));
  };
  const onPointerUp = () => {
    const d = drag.current;
    drag.current = null;
    if (d && !d.moved) onSelect(d.node);
  };

  const center = (id: number) => {
    const b = byId.get(id)!;
    return { x: b.x + BOX_W / 2, top: b.y, bottom: b.y + BOX_H };
  };

  return (
    <div
      ref={host}
      className="relative h-full cursor-grab touch-none overflow-hidden bg-muted/40 select-none active:cursor-grabbing"
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={onPointerUp}
      onPointerCancel={() => (drag.current = null)}
    >
      <svg className="absolute inset-0 h-full w-full">
        <defs>
          <marker id="plan-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="9" markerHeight="9" markerUnits="userSpaceOnUse" orient="auto">
            <path d="M0,0 L10,5 L0,10 z" fill={planEdgeColor(false, scheme)} />
          </marker>
          <marker id="plan-arrow-hot" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="9" markerHeight="9" markerUnits="userSpaceOnUse" orient="auto">
            <path d="M0,0 L10,5 L0,10 z" fill="var(--primary)" />
          </marker>
        </defs>
        <g transform={`translate(${view.x},${view.y}) scale(${view.k})`}>
          {layout.edges.map((e) => {
            const a = center(e.from);
            const b = center(e.to);
            const mid = (a.top + b.bottom) / 2;
            const hot = selected === e.from || selected === e.to;
            const w = edgeWidth(e.rows, maxRows);
            return (
              <g key={e.from}>
                <path
                  d={`M${a.x},${a.top} C${a.x},${mid} ${b.x},${mid} ${b.x},${b.bottom + 2}`}
                  fill="none"
                  stroke={planEdgeColor(hot, scheme)}
                  strokeOpacity={hot ? 0.8 : 1}
                  strokeWidth={w}
                  markerEnd={hot ? "url(#plan-arrow-hot)" : "url(#plan-arrow)"}
                />
                {e.rows !== null && view.k > 0.45 && (
                  <text
                    x={(a.x + b.x) / 2 + w / 2 + 4}
                    y={mid + 4}
                    className="fill-muted-foreground text-[10px] tabular-nums"
                    stroke="var(--background)"
                    strokeWidth={3}
                    style={{ paintOrder: "stroke" }}
                  >
                    {tr("explain.compactrows", { rows: compactRows(Math.round(e.rows)) })}</text>
                )}
              </g>
            );
          })}
          {layout.boxes.map((b) => {
            const n = plan.nodes[b.id];
            const share = selfShare(plan, n);
            const level = heatLevel(share);
            const sev = worst(issues.get(n.id));
            const sel = selected === n.id;
            return (
              <g key={b.id} data-node={b.id} transform={`translate(${b.x},${b.y})`} className="cursor-pointer" opacity={n.neverExecuted ? 0.5 : 1}>
                <rect
                  width={BOX_W}
                  height={BOX_H}
                  rx={7}
                  fill="var(--background)"
                  stroke={sel ? "var(--primary)" : sev === "critical" ? "var(--destructive)" : "var(--border-strong)"}
                  strokeWidth={sel ? 2 : 1}
                />
                <circle cx={13} cy={16} r={3.5} fill={KIND_FILL[n.kind] ?? "var(--border-strong)"} />
                <text x={22} y={20} className={cn("text-[12px] font-semibold", n.kind === "fullScan" ? "fill-destructive" : "fill-foreground")}>
                  {fitText(n.role ? `${n.label} · ${n.role}` : n.label, 22)}
                </text>
                <text x={10} y={37} className="fill-muted-foreground font-mono text-[10.5px]">
                  {fitText(secondLine(n), 29)}
                </text>
                <text x={10} y={52} className={cn("text-[10.5px] tabular-nums", misestimated(n) ? "fill-destructive" : "fill-muted-foreground")}>
                  {fitText(thirdLine(plan, n), 31)}
                </text>
                {level > 0 && share !== null && (
                  <rect x={1} y={BOX_H - 4} width={Math.max(6, (BOX_W - 2) * share)} height={3} rx={1.5} fill={HEAT[level]} />
                )}
                {sev && (
                  <g transform={`translate(${BOX_W - 14},14)`}>
                    <circle r={7} fill={sev === "critical" ? "var(--destructive)" : sev === "warning" ? "var(--warning)" : "var(--primary)"} />
                    <text y={3.5} textAnchor="middle" className="fill-white text-[10px] font-bold">
                      !
                    </text>
                  </g>
                )}
              </g>
            );
          })}
        </g>
      </svg>
      <div className="absolute right-2 bottom-2 flex items-center gap-0.5 rounded-md border border-border bg-popover p-0.5 shadow-popover" onPointerDown={(e) => e.stopPropagation()}>
        <Button variant="ghost" size="icon-sm" title={tr("explain.zoomOut")} onClick={() => zoomAt(1 / 1.25, (host.current?.clientWidth ?? 0) / 2, (host.current?.clientHeight ?? 0) / 2)}>
          <Minus />
        </Button>
        <span className="w-10 text-center text-[11px] text-muted-foreground tabular-nums">{Math.round(view.k * 100)}%</span>
        <Button variant="ghost" size="icon-sm" title={tr("explain.zoom")} onClick={() => zoomAt(1.25, (host.current?.clientWidth ?? 0) / 2, (host.current?.clientHeight ?? 0) / 2)}>
          <Plus />
        </Button>
        <Button variant="ghost" size="icon-sm" title={tr("explain.fitWindow")} onClick={fit}>
          <Maximize2 />
        </Button>
      </div>
      <div className="pointer-events-none absolute bottom-2 left-2 text-[10.5px] text-faint-foreground">
        {tr("explain.dragScrollPanPinchScroll")}</div>
    </div>
  );
}
