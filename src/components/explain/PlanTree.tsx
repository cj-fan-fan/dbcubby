// The plan as a collapsible tree with columns: rows (estimate → actual), loops, self time with a
// heat bar, total time, cost, buffers. Rows have a fixed height and only the visible ones are
// rendered, so plans of thousands of nodes scroll and expand smoothly.
import { ChevronRight } from "lucide-react";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";

import {
  ancestors,
  compactRows,
  exactRows,
  type Issue,
  issuesByNode,
  NAME_COL_MAX,
  NAME_COL_MIN,
  nameColumnWidth,
  type Plan,
  type PlanNode,
  planCost,
  planMs,
  planTotal,
  relationName,
  selfShare,
  type TreeRow,
  visibleRows,
} from "@/lib/explain";
import { cn } from "@/lib/utils";

import { Chip, HeatBar, IndexLink, KindDot, nodeChips, percent, RowsCell, SeverityIcon, TableLink, worst } from "./bits";
import { tr } from "@/i18n";

const ROW = 26;
const INDENT = 14;

export interface NodeLinks {
  table?: (n: PlanNode) => void;
  index?: (n: PlanNode) => void;
}

interface Column {
  key: string;
  label: string;
  title: string;
  width: number;
  cell: (n: PlanNode) => React.ReactNode;
}

function columns(plan: Plan): Column[] {
  const analyze = plan.mode === "analyze";
  const has = (f: (n: PlanNode) => boolean) => plan.nodes.some(f);
  const total = planTotal(plan);
  const cols: Column[] = [];
  if (has((n) => n.estRows !== null || n.actRows !== null)) {
    cols.push({
      key: "rows",
      label: analyze ? tr("explain.rowsEstActual") : tr("explain.estRows"),
      title: analyze ? tr("explain.rowsOutputPerLoopDatabases") : tr("explain.rowsOutputPerLoopEstimated"),
      width: analyze ? 118 : 80,
      cell: (n) => <RowsCell n={n} analyze={analyze} />,
    });
  }
  if (has((n) => (n.loops ?? 1) > 1 || (n.estLoops ?? 1) > 1)) {
    cols.push({
      key: "loops",
      label: tr("explain.loopsHeader"),
      title: analyze ? tr("explain.howManyTimesNodeRan") : tr("explain.howManyTimesNodeEstimated"),
      width: 52,
      cell: (n) => {
        const l = analyze ? n.loops : (n.estLoops ?? n.loops);
        return l !== null && l !== 1 ? <span className={cn(l >= 1000 && "text-warning")}>{compactRows(l)}</span> : null;
      },
    });
  }
  if (total) {
    const byTime = total.by === "time";
    cols.push({
      key: "self",
      label: byTime ? tr("explain.ownTimeTitle") : tr("explain.ownCostTitle"),
      title: byTime ? tr("explain.onlyNodesOwnTimeWithout") : tr("explain.onlyNodesOwnCostBar"),
      width: 136,
      cell: (n) => {
        const share = selfShare(plan, n);
        const v = byTime ? n.selfMs : n.selfCost;
        if (v === null) return null;
        return (
          <span className="flex w-full items-center gap-1.5">
            <HeatBar share={share} />
            <span className="flex-1 text-right">{byTime ? planMs(v) : planCost(v)}</span>
            <span className="w-8 text-right text-faint-foreground">{percent(share)}</span>
          </span>
        );
      },
    });
  }
  if (has((n) => n.timeMs !== null)) {
    cols.push({
      key: "time",
      label: tr("explain.totalTimeTitle"),
      title: tr("explain.childrenAllLoopsAddedUp"),
      width: 74,
      cell: (n) => (n.timeMs !== null ? planMs(n.timeMs) : null),
    });
  }
  // Measured plans show time; their cost stays in the summary and the details.
  if (has((n) => n.totalCost !== null) && !has((n) => n.timeMs !== null)) {
    cols.push({
      key: "cost",
      label: tr("explain.cost"),
      title: tr("explain.databasesEstimatedTotalCostChildren"),
      width: 72,
      cell: (n) => (n.totalCost !== null ? planCost(n.totalCost) : null),
    });
  }
  if (has((n) => n.buffers !== null)) {
    cols.push({
      key: "buffers",
      label: tr("explain.buffersHitRead"),
      title: tr("explain.sharedBuffersPagesHitMemory"),
      width: 96,
      cell: (n) =>
        n.buffers ? (
          <span>
            {compactRows(n.buffers.sharedHit)}
            <span className="text-faint-foreground"> / </span>
            <span className={cn(n.buffers.sharedRead > 0 && "text-warning")}>{compactRows(n.buffers.sharedRead)}</span>
          </span>
        ) : null,
    });
  }
  if (has((n) => n.docsExamined !== null)) {
    cols.push({
      key: "docs",
      label: tr("explain.docsExaminedTitle"),
      title: tr("explain.howManyDocumentsWereRead"),
      width: 78,
      cell: (n) => (n.docsExamined !== null ? compactRows(n.docsExamined) : null),
    });
  }
  if (has((n) => n.keysExamined !== null)) {
    cols.push({
      key: "keys",
      label: tr("explain.keysExaminedTitle"),
      title: tr("explain.howManyIndexKeysWere"),
      width: 80,
      cell: (n) => (n.keysExamined !== null ? compactRows(n.keysExamined) : null),
    });
  }
  return cols;
}

export function PlanTree({
  plan,
  selected,
  onSelect,
  collapsed,
  setCollapsed,
  links,
}: {
  plan: Plan;
  selected: number | null;
  onSelect: (id: number | null) => void;
  collapsed: ReadonlySet<number>;
  setCollapsed: (fn: (prev: ReadonlySet<number>) => ReadonlySet<number>) => void;
  links: NodeLinks;
}) {
  const rows = useMemo(() => visibleRows(plan, collapsed), [plan, collapsed]);
  const cols = useMemo(() => columns(plan), [plan]);
  const issues = useMemo(() => issuesByNode(plan), [plan]);
  const scroller = useRef<HTMLDivElement>(null);
  const [port, setPort] = useState({ top: 0, height: 600 });
  // The 操作 column is as wide as the plan needs (the other columns scroll into view) and can
  // be dragged wider or narrower; double-click the handle to go back.
  const autoName = useMemo(
    () => nameColumnWidth(plan, { chips: (n) => nodeChips(n).map((c) => c.text), flagged: (n) => issues.has(n.id) }),
    [plan, issues],
  );
  const [dragged, setDragged] = useState<number | null>(null);
  const nameW = dragged ?? autoName;
  const width = nameW + cols.reduce((a, c) => a + c.width, 0) + 8;
  const resizing = useRef<{ x: number; w: number } | null>(null);

  useLayoutEffect(() => {
    const el = scroller.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setPort({ top: el.scrollTop, height: el.clientHeight }));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // A node picked elsewhere (graph, issue list): open the way to it, then bring it into view.
  const reveal = useRef<number | null>(null);
  useEffect(() => {
    reveal.current = selected;
  }, [selected]);
  useEffect(() => {
    if (selected === null || reveal.current !== selected) return;
    const hidden = ancestors(plan, selected).filter((a) => collapsed.has(a));
    if (hidden.length > 0) {
      setCollapsed((prev) => {
        const next = new Set(prev);
        for (const a of hidden) next.delete(a);
        return next;
      });
      return;
    }
    reveal.current = null;
    const i = rows.findIndex((r) => r.id === selected);
    const el = scroller.current;
    if (i < 0 || !el) return;
    const y = i * ROW;
    const visible = el.clientHeight - ROW; // below the header
    if (y < el.scrollTop) el.scrollTop = y;
    else if (y + ROW > el.scrollTop + visible) el.scrollTop = y + ROW - visible;
  }, [selected, rows, plan, collapsed, setCollapsed]);

  const toggle = (id: number) =>
    setCollapsed((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });

  const onKey = (e: React.KeyboardEvent) => {
    const i = selected === null ? -1 : rows.findIndex((r) => r.id === selected);
    const row = i >= 0 ? rows[i] : null;
    const move = (j: number) => {
      const r = rows[Math.max(0, Math.min(rows.length - 1, j))];
      if (r) {
        reveal.current = r.id;
        onSelect(r.id);
      }
    };
    switch (e.key) {
      case "ArrowDown":
        move(i + 1);
        break;
      case "ArrowUp":
        move(i < 0 ? 0 : i - 1);
        break;
      case "ArrowRight":
        if (row?.hasChildren && collapsed.has(row.id)) toggle(row.id);
        else if (row?.hasChildren) move(i + 1);
        break;
      case "ArrowLeft":
        if (row?.hasChildren && !collapsed.has(row.id)) toggle(row.id);
        else if (row) {
          const p = plan.nodes[row.id].parent;
          if (p !== null) {
            reveal.current = p;
            onSelect(p);
          }
        }
        break;
      case "Escape":
        onSelect(null);
        break;
      default:
        return;
    }
    e.preventDefault();
  };

  const first = Math.max(0, Math.floor(port.top / ROW) - 10);
  const last = Math.min(rows.length, Math.ceil((port.top + port.height) / ROW) + 10);

  return (
    <div
      ref={scroller}
      tabIndex={0}
      onKeyDown={onKey}
      onScroll={(e) => {
        const top = e.currentTarget.scrollTop;
        setPort((p) => (p.top === top ? p : { ...p, top }));
      }}
      className="h-full overflow-auto outline-none"
    >
      <div style={{ minWidth: width }}>
        <div
          className="sticky top-0 z-10 flex border-b border-border bg-background text-[10.5px] text-muted-foreground"
          style={{ height: ROW }}
        >
          <div className="relative flex flex-1 items-center pl-7" style={{ minWidth: nameW }}>
            {tr("explain.operation")}<span className="ml-1.5 text-faint-foreground">{tr("explain.nodesTotal", { nodesCount: exactRows(plan.nodes.length) })}</span>
            <div
              role="separator"
              aria-orientation="vertical"
              title={tr("explain.dragResizeDoubleClickReset")}
              className="absolute inset-y-0 hover:bg-active"
              style={{ right: -3, width: 6, cursor: "col-resize" }}
              onPointerDown={(e) => {
                e.preventDefault();
                const el = e.currentTarget as HTMLElement;
                el.setPointerCapture(e.pointerId);
                resizing.current = { x: e.clientX, w: el.parentElement?.getBoundingClientRect().width ?? nameW };
              }}
              onPointerMove={(e) => {
                const r = resizing.current;
                if (r) setDragged(Math.round(Math.min(NAME_COL_MAX * 2, Math.max(NAME_COL_MIN - 100, r.w + e.clientX - r.x))));
              }}
              onPointerUp={() => (resizing.current = null)}
              onPointerCancel={() => (resizing.current = null)}
              onDoubleClick={() => setDragged(null)}
            />
          </div>
          {cols.map((c) => (
            <div key={c.key} className="flex items-center justify-end px-2" style={{ width: c.width }} title={c.title}>
              {c.label}
            </div>
          ))}
        </div>
        <div className="relative" style={{ height: rows.length * ROW }}>
          {rows.slice(first, last).map((r, k) => (
            <TreeRowView
              key={r.id}
              row={r}
              top={(first + k) * ROW}
              node={plan.nodes[r.id]}
              cols={cols}
              issues={issues.get(r.id)}
              selected={selected === r.id}
              open={!collapsed.has(r.id)}
              onToggle={() => toggle(r.id)}
              onSelect={() => onSelect(r.id)}
              links={links}
              nameW={nameW}
            />
          ))}
        </div>
      </div>
    </div>
  );
}

function TreeRowView({
  row,
  top,
  node: n,
  cols,
  issues,
  selected,
  open,
  onToggle,
  onSelect,
  links,
  nameW,
}: {
  row: TreeRow;
  top: number;
  nameW: number;
  node: PlanNode;
  cols: Column[];
  issues: Issue[] | undefined;
  selected: boolean;
  open: boolean;
  onToggle: () => void;
  onSelect: () => void;
  links: NodeLinks;
}) {
  const rel = relationName(n);
  const sev = worst(issues);
  const chips = nodeChips(n);
  return (
    <div
      role="treeitem"
      aria-selected={selected}
      aria-expanded={row.hasChildren ? open : undefined}
      data-node={n.id}
      onMouseDown={onSelect}
      onDoubleClick={row.hasChildren ? onToggle : undefined}
      className={cn(
        "absolute inset-x-0 flex cursor-default items-center text-xs tabular-nums",
        selected ? "bg-selection" : "hover:bg-hover",
        n.neverExecuted && "opacity-50",
      )}
      style={{ top, height: ROW }}
    >
      <div
        className="relative flex h-full min-w-0 flex-1 items-center gap-1.5 overflow-hidden pr-2"
        style={{ minWidth: nameW, paddingLeft: 6 + row.depth * INDENT }}
      >
        {Array.from({ length: row.depth }, (_, i) => (
          <span key={i} className="absolute inset-y-0 border-l border-border" style={{ left: 6 + i * INDENT + 6 }} />
        ))}
        {row.hasChildren ? (
          <button
            type="button"
            tabIndex={-1}
            aria-label={open ? tr("explain.collapse") : tr("explain.expand")}
            onMouseDown={(e) => e.stopPropagation()}
            onClick={onToggle}
            className="flex size-3.5 shrink-0 items-center justify-center rounded-[3px] text-muted-foreground hover:bg-active"
          >
            <ChevronRight className={cn("size-3 transition-transform duration-100", open && "rotate-90")} />
          </button>
        ) : (
          <span className="w-3.5 shrink-0" />
        )}
        <KindDot kind={n.kind} />
        {n.role && <span className="shrink-0 rounded-[3px] bg-muted px-1 text-[10.5px] text-muted-foreground">{n.role}</span>}
        <span className={cn("shrink-0 font-medium", n.kind === "fullScan" && "text-destructive")}>{n.label}</span>
        {sev && <SeverityIcon severity={sev} />}
        {rel && (
          <TableLink name={n.relation ?? rel} alias={n.alias} title={rel} onClick={links.table ? () => links.table!(n) : undefined} className="min-w-[4.5rem]" />
        )}
        {n.index && <IndexLink name={n.index} onClick={links.index ? () => links.index!(n) : undefined} className="min-w-[4.5rem]" />}
        {n.detail && <span className="min-w-0 shrink-[3] truncate text-muted-foreground">{n.detail}</span>}
        {n.op && n.op !== n.label && (
          <span className="min-w-0 shrink-[4] truncate font-mono text-[10.5px] text-faint-foreground" title={n.op}>
            {n.op}
          </span>
        )}
        {/* Cut first when the column is narrow; the details panel has them all. */}
        {chips.length > 0 && (
          <span className="flex min-w-0 shrink-[6] gap-1 overflow-hidden">
            {chips.map((c, i) => (
              <Chip key={i} {...c} />
            ))}
          </span>
        )}
      </div>
      {cols.map((c) => (
        <div key={c.key} className="flex h-full shrink-0 items-center justify-end overflow-hidden px-2 whitespace-nowrap" style={{ width: c.width }}>
          {c.cell(n)}
        </div>
      ))}
    </div>
  );
}
