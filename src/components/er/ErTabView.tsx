// ER diagram tab: the tables of a database / schema (or around one table) with their foreign
// keys. Laid out automatically; tables can be dragged (positions are kept per diagram). Drag
// the background or scroll to pan, pinch or ⌘ + scroll to zoom. Click a table to light up its
// relations, a line for the foreign key's details; double-click a table to open its data.
// Loaded the first time a diagram is opened (with the layout and export code).
import {
  Crosshair,
  Download,
  FileCode2,
  Loader2,
  Maximize2,
  Minus,
  PencilRuler,
  Plus,
  RefreshCw,
  RotateCcw,
  Search,
  Spline,
  Table2,
  Trash2,
  X,
} from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { flushSync } from "react-dom";

import { Toggle } from "@/components/connection/formBits";
import { showDdlText } from "@/components/design/dialogs";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import {
  ContextMenu,
  ContextMenuContent,
  ContextMenuItem,
  ContextMenuSeparator,
  ContextMenuTrigger,
} from "@/components/ui/context-menu";
import { useColorScheme } from "@/hooks/useColorScheme";
import { api, toDbError } from "@/lib/api";
import { registerTabActions } from "@/lib/commands";
import {
  ACTION_LABELS,
  BOX_PAD,
  boxSize,
  cardinalityText,
  DEFAULT_OPTIONS,
  type ErLayoutSaved,
  type ErMode,
  type ErModel,
  type ErOptions,
  type ErTableKey,
  fitWidth,
  HEADER_H,
  linkDirection,
  MODE_LABELS,
  mermaid,
  type Relation,
  relationColumns,
  ROW_H,
  schemasOf,
  shownColumns,
  signature,
  suggestions,
  tableId,
  tableLabel,
  tableRef,
  textWidth,
  toVirtual,
  viewOf,
  type VirtualRelation,
  type VirtualSet,
  virtualRelations,
} from "@/lib/er";
import { bounds, groupFrames, layoutEr, type LEdge, type LNode, type Point, type Rect } from "@/lib/erLayout";
import { type RBox, type REdge, Router } from "@/lib/erRoute";
import { type BriefIndex, firstLines } from "@/lib/notes";
import type { DbError } from "@/lib/types";
import { cn } from "@/lib/utils";
import { keys, onlyCmd } from "@/lib/keys";
import { onSchemaRefresh, useConnections } from "@/stores/connections";
import { useNotes } from "@/stores/notes";
import { type ErTab, placeNow, stuck, tabMoved, useTabs } from "@/stores/tabs";

import {
  type BoxState,
  DARK,
  EdgeView,
  type EdgeState,
  FONT,
  Frames,
  LIGHT,
  MinimapBoxes,
  packPoints,
  rowText,
  rowY,
  type SceneBox,
  TableBox,
} from "./ErScene";
import { copyText, exportBaseName, type ExportKind, pickExportPath, pngBase64, saveExport, svgDocument } from "./erExport";
import { NoteEditor, sameLink, VirtualDialog, VirtualPanel } from "./VirtualRelations";
import { tr } from "@/i18n";

type View = { x: number; y: number; k: number };
type Sel = { kind: "table"; id: string } | { kind: "rel"; id: string } | null;
type Press = {
  x: number;
  y: number;
  moved: boolean;
  tid: string | null;
  rid: string | null;
  ox: number;
  oy: number;
  vx: number;
  vy: number;
  /** Dragging a link from this column (a virtual relation). */
  link: { tid: string; col: string } | null;
};
type ColRef = { tid: string; col: string };
type LinkDrag = { from: ColRef; x: number; y: number; over: ColRef | null };
type MenuTarget = { tid: string | null; col: string | null; rid: string | null };
type Hover = { tid: string; col: string | null; x: number; y: number };

const MIN_K = 0.04;
const MAX_K = 2.5;
/** Below this zoom the column rows are drawn as bars (unreadable text is only noise). */
const LOD_K = 0.42;
/** Diagrams with at least this many tables get a minimap. */
const MINIMAP_AT = 25;
const MAX_DEPTH = 6;

const stop = (e: React.SyntheticEvent) => e.stopPropagation();

const clamp = (v: number, lo: number, hi: number) => Math.max(lo, Math.min(hi, v));

function layoutKey(tab: ErTab): string {
  return [tab.connId, tab.database, tab.schema ?? "*", tab.focus ?? ""].join("\u001f");
}

/** Options saved with an older or damaged layout: keep what is valid. */
function savedOptions(o: Partial<ErOptions> | null | undefined): Partial<ErOptions> {
  const out: Partial<ErOptions> = {};
  if (!o) return out;
  if (o.mode && o.mode in MODE_LABELS) out.mode = o.mode;
  if (typeof o.inferred === "boolean") out.inferred = o.inferred;
  if (typeof o.hideIsolated === "boolean") out.hideIsolated = o.hideIsolated;
  if (typeof o.depth === "number" && o.depth >= 1) out.depth = Math.min(MAX_DEPTH, Math.round(o.depth));
  return out;
}

function seconds(ms: number): string {
  return ms < 1000 ? tr("er.s", { seconds: (ms / 1000).toFixed(2) }) : tr("er.s", { seconds: (ms / 1000).toFixed(1) });
}

export default function ErTabView({ tab, active }: { tab: ErTab; active: boolean }) {
  const scheme = useColorScheme();
  // The database's notes (1.8.0): shown with the comments when hovering a table or column.
  const notes = useNotes((s) => s.briefs[`${tab.connId}\u0000${tab.database}`]);
  useEffect(() => void useNotes.getState().brief(tab.connId, tab.database), [tab.connId, tab.database]);
  const [model, setModel] = useState<ErModel | null>(null);
  const [error, setError] = useState<DbError | null>(null);
  const [loading, setLoading] = useState(true);
  const [options, setOptions] = useState<ErOptions>(DEFAULT_OPTIONS);
  const [manual, setManual] = useState<Record<string, Point>>({});
  const [drag, setDrag] = useState<{ id: string; x: number; y: number } | null>(null);
  const [sel, setSel] = useState<Sel>(null);
  const [search, setSearch] = useState("");
  const [matchAt, setMatchAt] = useState(0);
  const [hover, setHover] = useState<Hover | null>(null);
  const [menu, setMenu] = useState<MenuTarget>({ tid: null, col: null, rid: null });
  const menuFor = menu.tid;
  const [vset, setVset] = useState<VirtualSet | null>(null);
  const [vpanel, setVpanel] = useState(false);
  const [vdialog, setVdialog] = useState<VirtualRelation | null>(null);
  const [preview, setPreview] = useState<Relation | null>(null);
  const [linkDrag, setLinkDrag] = useState<LinkDrag | null>(null);
  const [hoverRow, setHoverRow] = useState<ColRef | null>(null);
  const [exportOpen, setExportOpen] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [zoom, setZoom] = useState(1);
  const [renderMs, setRenderMs] = useState<number | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  const key = layoutKey(tab);
  const host = useRef<HTMLDivElement>(null);
  const layer = useRef<HTMLDivElement>(null);
  const svgRef = useRef<SVGSVGElement>(null);
  const sceneRef = useRef<SVGGElement>(null);
  const miniSvg = useRef<SVGSVGElement>(null);
  const miniRect = useRef<SVGRectElement>(null);
  const searchRef = useRef<HTMLInputElement>(null);
  const v = useRef<View>({ x: 0, y: 0, k: 1 });
  const idle = useRef(0);
  const press = useRef<Press | null>(null);
  const lastClick = useRef<{ tid: string; at: number } | null>(null);
  const pendingDrag = useRef<{ id: string; x: number; y: number } | null>(null);
  const dragFrame = useRef(0);
  const hoverKey = useRef("");
  const hoverTimer = useRef(0);
  const renderStart = useRef<number | null>(null);
  const router = useRef(new Router());
  /** Drag timing: when the frame's update started, and the samples of this drag. */
  const frameStart = useRef<{ t: number; routed: number; ms: number } | null>(null);
  const frameLog = useRef<{ total: number; route: number; routed: number }[]>([]);
  const fitPending = useRef(true);
  /** The user changed positions or options since the diagram was opened: save them. */
  const dirty = useRef(false);
  const modelRef = useRef<ErModel | null>(null);
  modelRef.current = model;

  const patchTab = useCallback((p: Partial<ErTab>) => useTabs.getState().patchTab(tab.id, p), [tab.id]);

  // ---- Loading --------------------------------------------------------------------------------

  const load = useCallback(
    async (first: boolean) => {
      const cur = useTabs.getState().tabs.find((t) => t.id === tab.id);
      // The diagram shown is of another place: it stays until 刷新 on the line above.
      if (modelRef.current && cur && tabMoved(cur)) return void stuck(tab.id);
      renderStart.current = performance.now();
      setLoading(true);
      patchTab({ busy: true, status: { text: tr("grid.readingTableStructure") } });
      try {
        const conns = useConnections.getState();
        if (!(await conns.connect(tab.connId))) {
          throw useConnections.getState().status[tab.connId]?.error ?? ({ kind: "connection", message: tr("tabs.notConnected") } satisfies DbError);
        }
        const place = placeNow(tab.connId);
        const [m, saved, vs] = await Promise.all([
          api.erModel(tab.connId, tab.database, tab.schema),
          first ? api.erLayoutGet(key).catch(() => null) : Promise.resolve<ErLayoutSaved | null>(null),
          api.vrelGet(tab.connId, tab.database).catch(() => null),
        ]);
        // Changed while it was read: not known where the tables are from.
        if (placeNow(tab.connId)?.key !== place?.key) throw { kind: "config", message: tr("tabs.changedWhileReading") } satisfies DbError;
        patchTab({ from: place ?? null });
        setVset(vs);
        if (first && saved) {
          setManual(Object.fromEntries(Object.entries(saved.positions ?? {}).map(([id, [x, y]]) => [id, { x, y }])));
          setOptions((o) => ({ ...o, ...savedOptions(saved.options) }));
        }
        setModel(m);
        setError(null);
      } catch (e) {
        const err = toDbError(e);
        renderStart.current = null;
        setError(err);
        patchTab({ busy: false, status: { text: err.message, tone: "error" } });
      } finally {
        setLoading(false);
      }
    },
    [tab.connId, tab.database, tab.schema, key, patchTab],
  );

  useEffect(() => {
    void load(true);
  }, [load]);

  // The structure changed (designer, table operations, DDL in a query tab, sidebar refresh).
  useEffect(() => {
    let timer = 0;
    const off = onSchemaRefresh((connId, db) => {
      if (connId !== tab.connId) return;
      const related = db === undefined || db === tab.database || !!modelRef.current?.tables.some((t) => t.external && t.schema === db);
      if (!related) return;
      window.clearTimeout(timer);
      timer = window.setTimeout(() => void load(false), db === undefined ? 600 : 250);
    });
    return () => {
      off();
      window.clearTimeout(timer);
    };
  }, [tab.connId, tab.database, load]);

  // ---- What is drawn --------------------------------------------------------------------------

  const multi = useMemo(() => (model ? schemasOf(model).length > 1 : false), [model]);
  // Virtual relations and the suggestions still open (app data, merged into the model here).
  const vrel = useMemo(() => (model ? virtualRelations(model, vset) : { relations: [], stale: [] }), [model, vset]);
  const suggested = useMemo(() => (model ? suggestions(model, vset) : []), [model, vset]);
  const view = useMemo(
    () => (model ? viewOf(model, options, tab.focus, { virtual: vrel.relations, suggested }) : null),
    [model, options, tab.focus, vrel, suggested],
  );
  const label = useCallback((k: ErTableKey) => (model ? tableLabel(model, k, multi) : k.name), [model, multi]);

  const boxes = useMemo<SceneBox[]>(() => {
    if (!model || !view) return [];
    const related = relationColumns(view.relations);
    return view.tables.map((t) => {
      const id = tableId(t);
      // Several schemas are drawn as labelled frames, so a box inside one needs no prefix.
      const full = tableLabel(model, t, multi);
      const l = multi ? t.name : full;
      const cols = shownColumns(t, options.mode, related.get(id));
      return { id, table: t, label: l, full, cols, ...boxSize(l, cols) };
    });
  }, [model, view, options.mode, multi]);
  const boxById = useMemo(() => new Map(boxes.map((b) => [b.id, b])), [boxes]);
  const nodes = useMemo<LNode[]>(
    () => boxes.map((b) => ({ id: b.id, group: multi ? (b.table.schema ?? "") : "", w: b.w, h: b.h })),
    [boxes, multi],
  );
  const auto = useMemo(() => {
    const edges: LEdge[] = (view?.relations ?? []).map((r) => ({ from: tableId(r.from), to: tableId(r.to) }));
    return layoutEr(nodes, edges, [model?.schema ?? "", "public"]);
  }, [nodes, view, model]);

  const pos = useMemo(() => {
    const p = new Map(auto.pos);
    for (const [id, q] of Object.entries(manual)) if (p.has(id)) p.set(id, q);
    if (drag && p.has(drag.id)) p.set(drag.id, { x: drag.x, y: drag.y });
    return p;
  }, [auto, manual, drag]);
  const frames = useMemo(() => groupFrames(nodes, pos), [nodes, pos]);
  const content = useMemo<Rect>(
    () =>
      bounds([
        ...boxes.map((b) => ({ ...(pos.get(b.id) ?? { x: 0, y: 0 }), w: b.w, h: b.h })),
        ...frames.map((f) => f.rect),
      ]),
    [boxes, pos, frames],
  );
  const contentRef = useRef(content);
  contentRef.current = content;
  const groupLabel = useCallback((g: string) => (g ? g : (model?.database ?? "")), [model]);

  // Drawn: the view's relations, and a suggestion being previewed from the panel.
  const drawn = useMemo(() => {
    const rels = view?.relations ?? [];
    if (!preview || rels.some((r) => r.id === preview.id) || !boxById.has(tableId(preview.from)) || !boxById.has(tableId(preview.to))) return rels;
    return [...rels, preview];
  }, [view, preview, boxById]);
  const relById = useMemo(() => new Map([...drawn, ...suggested].map((r) => [r.id, r])), [drawn, suggested]);
  const shownSel = exporting ? null : sel;
  const selRel = shownSel?.kind === "rel" ? (relById.get(shownSel.id) ?? null) : null;
  const selBox = shownSel?.kind === "table" ? (boxById.get(shownSel.id) ?? null) : null;

  // Tables and columns the selection lights up; everything else is dimmed.
  const lit = useMemo(() => {
    const focusSel: Sel = !exporting && preview ? { kind: "rel", id: preview.id } : shownSel;
    if (!focusSel || !view) return null;
    const rels =
      focusSel.kind === "table"
        ? drawn.filter((r) => tableId(r.from) === focusSel.id || tableId(r.to) === focusSel.id)
        : drawn.filter((r) => r.id === focusSel.id);
    if (focusSel.kind === "rel" && rels.length === 0) return null;
    const tables = new Set<string>(focusSel.kind === "table" ? [focusSel.id] : []);
    const cols = new Map<string, string[]>();
    const add = (id: string, c: string[]) => cols.set(id, [...(cols.get(id) ?? []), ...c]);
    for (const r of rels) {
      tables.add(tableId(r.from));
      tables.add(tableId(r.to));
      add(tableId(r.from), r.fromColumns);
      add(tableId(r.to), r.toColumns);
    }
    return {
      tables,
      rels: new Set(rels.map((r) => r.id)),
      cols: new Map([...cols].map(([id, c]) => [id, c.join("\n")])),
    };
  }, [shownSel, view, drawn, preview, exporting]);

  const matches = useMemo(() => {
    const q = search.trim().toLowerCase();
    if (!q || exporting) return [];
    return boxes.filter((b) => b.full.toLowerCase().includes(q)).map((b) => b.id);
  }, [search, boxes, exporting]);
  const matchSet = useMemo(() => new Set(matches), [matches]);

  // Lines: routed around the boxes (lib/erRoute.ts). While a table is dragged only the lines
  // it touches are routed again; once it is dropped everything is.
  const rboxes = useMemo<RBox[]>(
    () => boxes.map((b) => ({ id: b.id, w: b.w, h: b.h, ...(pos.get(b.id) ?? { x: 0, y: 0 }) })),
    [boxes, pos],
  );
  const redges = useMemo<REdge[]>(() => {
    const out: REdge[] = [];
    for (const r of drawn) {
      const fid = tableId(r.from);
      const tid = tableId(r.to);
      const fb = boxById.get(fid);
      const tb = boxById.get(tid);
      const fp = pos.get(fid);
      const tp = pos.get(tid);
      if (!fb || !tb || !fp || !tp) continue;
      const fRow = fb.cols.findIndex((c) => c.name === r.fromColumns[0]);
      const tRow = tb.cols.findIndex((c) => c.name === r.toColumns[0]);
      const span = (row: number) => (row < 0 ? HEADER_H - 10 : ROW_H - 4);
      out.push({ id: r.id, from: { box: fid, y: fp.y + rowY(fRow), span: span(fRow) }, to: { box: tid, y: tp.y + rowY(tRow), span: span(tRow) } });
    }
    return out;
  }, [drawn, boxById, pos]);
  const dragging = drag !== null;
  const routes = useMemo(() => router.current.route(rboxes, redges, !dragging), [rboxes, redges, dragging]);
  const edges = useMemo(
    () =>
      drawn.flatMap((r) => {
        const route = routes.get(r.id);
        return route ? [{ rel: r, pts: packPoints(route.pts), fromDir: route.fromDir, toDir: route.toDir }] : [];
      }),
    [drawn, routes],
  );

  // Drag frame timing (status bar of development builds): the update of one frame, routing included.
  useLayoutEffect(() => {
    const s = frameStart.current;
    if (s === null) return;
    frameStart.current = null;
    const t = router.current.totals;
    frameLog.current.push({ total: performance.now() - s.t, route: t.ms - s.ms, routed: t.routed - s.routed });
  }, [drag]);

  const lod = !exporting && zoom < LOD_K;
  const pal = exporting || scheme === "light" ? LIGHT : DARK;

  // ---- Pan and zoom (on the layer's transform, outside React) -------------------------------

  const updateMini = useCallback(() => {
    const r = miniRect.current;
    const el = host.current;
    if (!r || !el) return;
    const { x, y, k } = v.current;
    r.setAttribute("x", String(-x / k));
    r.setAttribute("y", String(-y / k));
    r.setAttribute("width", String(el.clientWidth / k));
    r.setAttribute("height", String(el.clientHeight / k));
  }, []);

  const apply = useCallback(() => {
    const el = layer.current;
    if (!el) return;
    const { x, y, k } = v.current;
    el.style.transform = `translate(${x}px, ${y}px) scale(${k})`;
    // A layer of its own while moving; dropped afterwards so text is drawn sharp at the new zoom.
    el.style.willChange = "transform";
    window.clearTimeout(idle.current);
    idle.current = window.setTimeout(() => {
      if (layer.current) layer.current.style.willChange = "";
      setZoom(v.current.k);
    }, 160);
    updateMini();
  }, [updateMini]);

  const zoomAt = useCallback(
    (factor: number, cx: number, cy: number) => {
      const c = v.current;
      const k = clamp(c.k * factor, MIN_K, MAX_K);
      const f = k / c.k;
      v.current = { k, x: cx - (cx - c.x) * f, y: cy - (cy - c.y) * f };
      apply();
    },
    [apply],
  );

  const zoomCentre = (factor: number) => zoomAt(factor, (host.current?.clientWidth ?? 0) / 2, (host.current?.clientHeight ?? 0) / 2);

  const fit = useCallback(() => {
    const el = host.current;
    const b = contentRef.current;
    if (!el || b.w === 0) return;
    const w = el.clientWidth;
    const h = el.clientHeight;
    if (!w || !h) return;
    const k = clamp(Math.min((w - 48) / b.w, (h - 48) / b.h), MIN_K, 1);
    v.current = { k, x: (w - b.w * k) / 2 - b.x * k, y: Math.max(24, (h - b.h * k) / 2) - b.y * k };
    apply();
    setZoom(k);
  }, [apply]);

  /** Brings a table to the middle; zooms in when it would be too small to read. */
  const centreOn = useCallback(
    (id: string) => {
      const el = host.current;
      const p = pos.get(id);
      const b = boxById.get(id);
      if (!el || !p || !b) return;
      const k = Math.max(v.current.k, Math.min(0.9, MAX_K));
      v.current = { k, x: el.clientWidth / 2 - (p.x + b.w / 2) * k, y: el.clientHeight / 2 - (p.y + b.h / 2) * k };
      apply();
      setZoom(k);
    },
    [pos, boxById, apply],
  );

  // What was just selected moves out from under the panel that opens over the top-right corner.
  const panelEl = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const el = host.current;
    const panel = panelEl.current;
    if (!sel || !el || !panel) return;
    const rectOf = (id: string): Rect | null => {
      const p = pos.get(id);
      const b = boxById.get(id);
      return p && b ? { x: p.x, y: p.y, w: b.w, h: b.h } : null;
    };
    const rel = sel.kind === "rel" ? relById.get(sel.id) : undefined;
    const want = (rel ? [rectOf(tableId(rel.from)), rectOf(tableId(rel.to))] : [rectOf(sel.id)]).filter((r): r is Rect => !!r);
    if (want.length === 0) return;
    const r = bounds(want);
    const { x, y, k } = v.current;
    const s = { l: r.x * k + x, t: r.y * k + y, r: (r.x + r.w) * k + x, b: (r.y + r.h) * k + y };
    const hostBox = el.getBoundingClientRect();
    const box = panel.getBoundingClientRect();
    const pl = box.left - hostBox.left;
    const pb = box.bottom - hostBox.top;
    if (s.r <= pl - 8 || s.t >= pb + 8) return;
    const dx = pl - 16 - s.r;
    const dy = pb + 16 - s.t;
    const left = s.l + dx >= 8;
    const down = s.b + dy <= el.clientHeight - 8;
    if (left && (!down || -dx <= dy)) v.current = { ...v.current, x: x + dx };
    else if (down) v.current = { ...v.current, y: y + dy };
    else return;
    apply();
    // Only when the selection changes: dragging a selected box must not move the view.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sel]);

  useLayoutEffect(() => {
    if (fitPending.current && boxes.length > 0) {
      fitPending.current = false;
      fit();
    }
  });

  // Time from asking for the model to the diagram on screen.
  useLayoutEffect(() => {
    if (!model || renderStart.current === null) return;
    const started = renderStart.current;
    renderStart.current = null;
    requestAnimationFrame(() => setTimeout(() => setRenderMs(performance.now() - started), 0));
  }, [model]);

  useEffect(() => {
    if (!view || loading || error) return;
    const parts = [tr("er.tables", { tablesCount: view.tables.length }), tr("er.relations", { relationsCount: view.relations.length })];
    if (view.hiddenIsolated > 0) parts.push(tr("er.tablesWithoutRelationsHidden", { hiddenIsolated: view.hiddenIsolated }));
    if (renderMs !== null) parts.push(tr("er.rendered", { renderMs: seconds(renderMs) }));
    patchTab({ busy: false, status: { text: notice ?? parts.join(" · ") } });
  }, [view, loading, error, renderMs, notice, patchTab]);

  useEffect(() => {
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(null), 6000);
    return () => window.clearTimeout(t);
  }, [notice]);

  // Wheel: pan; pinch or ⌘ + wheel: zoom around the pointer. Safari-style gesture events for
  // the trackpad pinch (WebKit), wheel with ctrlKey elsewhere.
  useEffect(() => {
    const el = host.current;
    if (!el) return;
    let gesturing = false;
    let lastScale = 1;
    const onWheel = (e: WheelEvent) => {
      e.preventDefault();
      setHover(null);
      if (e.ctrlKey || e.metaKey) {
        if (gesturing) return;
        const r = el.getBoundingClientRect();
        zoomAt(clamp(Math.exp(-e.deltaY * 0.01), 0.5, 2), e.clientX - r.left, e.clientY - r.top);
      } else {
        v.current = { ...v.current, x: v.current.x - e.deltaX, y: v.current.y - e.deltaY };
        apply();
      }
    };
    const onGestureStart = (e: Event) => {
      e.preventDefault();
      gesturing = true;
      lastScale = 1;
    };
    const onGestureChange = (e: Event) => {
      e.preventDefault();
      const g = e as Event & { scale: number; clientX: number; clientY: number };
      const r = el.getBoundingClientRect();
      zoomAt(g.scale / lastScale, g.clientX - r.left, g.clientY - r.top);
      lastScale = g.scale;
    };
    const onGestureEnd = (e: Event) => {
      e.preventDefault();
      gesturing = false;
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    el.addEventListener("gesturestart", onGestureStart);
    el.addEventListener("gesturechange", onGestureChange);
    el.addEventListener("gestureend", onGestureEnd);
    const ro = new ResizeObserver(() => updateMini());
    ro.observe(el);
    return () => {
      el.removeEventListener("wheel", onWheel);
      el.removeEventListener("gesturestart", onGestureStart);
      el.removeEventListener("gesturechange", onGestureChange);
      el.removeEventListener("gestureend", onGestureEnd);
      ro.disconnect();
    };
  }, [apply, zoomAt, updateMini]);

  useEffect(() => updateMini());

  // ---- Saving positions and options -----------------------------------------------------------

  // The save waiting for the 400 ms pause (null once done).
  const pendingSave = useRef<(() => void) | null>(null);
  useEffect(() => {
    pendingSave.current = null;
    if (!dirty.current) return;
    const save = () => {
      pendingSave.current = null;
      const positions = Object.fromEntries(Object.entries(manual).map(([id, p]) => [id, [p.x, p.y] as [number, number]]));
      void api.erLayoutSave(key, { positions, options }).catch(() => {});
    };
    pendingSave.current = save;
    const t = window.setTimeout(save, 400);
    return () => window.clearTimeout(t);
  }, [manual, options, key]);
  // Closed (or re-mounted by a language switch) within the pause: save now, don't drop it.
  useEffect(() => () => pendingSave.current?.(), []);

  const setOption = <K extends keyof ErOptions>(k: K, value: ErOptions[K]) => {
    dirty.current = true;
    fitPending.current = true;
    setOptions((o) => ({ ...o, [k]: value }));
  };

  const resetLayout = () => {
    dirty.current = false;
    pendingSave.current = null;
    fitPending.current = true;
    setManual({});
    void api.erLayoutReset(key).catch(() => {});
  };

  // ---- Pointer: pan, drag tables, click, double-click ----------------------------------------

  const commitDrag = () => {
    cancelAnimationFrame(dragFrame.current);
    dragFrame.current = 0;
    const d = pendingDrag.current;
    pendingDrag.current = null;
    setDrag(null);
    const f = frameLog.current;
    frameLog.current = [];
    if (f.length >= 5) {
      const q = (a: number[], p: number) => [...a].sort((x, y) => x - y)[Math.min(a.length - 1, Math.floor(a.length * p))];
      const total = f.map((x) => x.total);
      const route = f.map((x) => x.route);
      const text = tr("er.draggedFcount", { fCount: f.length, median: q(total, 0.5).toFixed(1), p95: q(total, 0.95).toFixed(1), slowest: Math.max(...total).toFixed(1), routeMedian: q(route, 0.5).toFixed(1), rerouted: (f.reduce((a, x) => a + x.routed, 0) / f.length).toFixed(1) });
      console.info(tr("er.erTablesEdges", { boxesCount: boxes.length, edgesCount: edges.length, text }));
      if (import.meta.env.DEV) setNotice(text);
    }
    if (d) {
      dirty.current = true;
      setManual((m) => ({ ...m, [d.id]: { x: d.x, y: d.y } }));
    }
  };

  const openData = (id: string) => {
    const b = boxById.get(id);
    if (b && model) useTabs.getState().openTable(tab.connId, tableRef(model, b.table), { from: tab.from });
  };

  const trackHover = (e: React.PointerEvent) => {
    const t = e.target as Element;
    if (t.closest("[data-link]")) return;
    const tid = t.closest("[data-tid]")?.getAttribute("data-tid") ?? null;
    const col = tid ? (t.closest("[data-col]")?.getAttribute("data-col") ?? null) : null;
    setHoverRow((h) => (tid && col ? (h?.tid === tid && h.col === col ? h : { tid, col }) : null));
    const k = tid ? `${tid}\n${col ?? ""}` : "";
    if (k === hoverKey.current) return;
    hoverKey.current = k;
    window.clearTimeout(hoverTimer.current);
    setHover(null);
    if (!tid || !host.current) return;
    const r = host.current.getBoundingClientRect();
    const x = e.clientX - r.left;
    const y = e.clientY - r.top;
    hoverTimer.current = window.setTimeout(() => setHover({ tid, col, x, y }), 450);
  };

  /** The column row under a client point (for link drags). */
  const colAt = (x: number, y: number): ColRef | null => {
    const el = document.elementFromPoint(x, y);
    const tid = el?.closest("[data-tid]")?.getAttribute("data-tid");
    const col = el?.closest("[data-col]")?.getAttribute("data-col");
    return tid && col ? { tid, col } : null;
  };
  const scenePoint = (cx: number, cy: number): Point => {
    const r = host.current!.getBoundingClientRect();
    const { x, y, k } = v.current;
    return { x: (cx - r.left - x) / k, y: (cy - r.top - y) / k };
  };

  const onPointerDown = (e: React.PointerEvent) => {
    if (e.button !== 0 || !e.currentTarget.contains(e.target as Node)) return;
    const t = e.target as Element;
    const handle = t.closest("[data-link]");
    let link: ColRef | null = handle ? { tid: handle.getAttribute("data-link-tid")!, col: handle.getAttribute("data-link-col")! } : null;
    const tid = link ? null : (t.closest("[data-tid]")?.getAttribute("data-tid") ?? null);
    // ⌥ + drag on a column row links it too.
    const col = tid ? (t.closest("[data-col]")?.getAttribute("data-col") ?? null) : null;
    if (!link && e.altKey && tid && col) link = { tid, col };
    const rid = tid || link ? null : (t.closest("[data-rid]")?.getAttribute("data-rid") ?? null);
    const p = tid ? pos.get(tid) : undefined;
    press.current = {
      x: e.clientX,
      y: e.clientY,
      moved: false,
      tid: link ? null : tid,
      rid,
      ox: p?.x ?? 0,
      oy: p?.y ?? 0,
      vx: v.current.x,
      vy: v.current.y,
      link,
    };
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
    window.clearTimeout(hoverTimer.current);
    setHover(null);
    setExportOpen(false);
  };

  const onPointerMove = (e: React.PointerEvent) => {
    const d = press.current;
    if (!d) {
      trackHover(e);
      return;
    }
    const dx = e.clientX - d.x;
    const dy = e.clientY - d.y;
    if (!d.moved && Math.abs(dx) + Math.abs(dy) < 4) return;
    d.moved = true;
    if (d.link) {
      const from = d.link;
      const over = colAt(e.clientX, e.clientY);
      const pt = scenePoint(e.clientX, e.clientY);
      setLinkDrag({ from, x: pt.x, y: pt.y, over: over && !(over.tid === from.tid && over.col === from.col) ? over : null });
      return;
    }
    if (d.tid) {
      const k = v.current.k;
      pendingDrag.current = { id: d.tid, x: Math.round(d.ox + dx / k), y: Math.round(d.oy + dy / k) };
      if (!dragFrame.current) {
        dragFrame.current = requestAnimationFrame(() => {
          dragFrame.current = 0;
          frameStart.current = { t: performance.now(), ...router.current.totals };
          setDrag(pendingDrag.current);
        });
      }
    } else {
      v.current = { ...v.current, x: d.vx + dx, y: d.vy + dy };
      apply();
    }
  };

  const onPointerUp = (e: React.PointerEvent) => {
    const d = press.current;
    press.current = null;
    if (!d) return;
    if (d.link) {
      setLinkDrag(null);
      const over = d.moved ? colAt(e.clientX, e.clientY) : null;
      if (over && !(over.tid === d.link.tid && over.col === d.link.col)) startLink(d.link, over);
      else if (!d.moved) startLink(d.link, null);
      return;
    }
    if (d.moved) {
      if (d.tid) commitDrag();
      return;
    }
    if (d.tid) {
      const now = performance.now();
      if (lastClick.current?.tid === d.tid && now - lastClick.current.at < 400) {
        lastClick.current = null;
        setSel({ kind: "table", id: d.tid });
        openData(d.tid);
        return;
      }
      lastClick.current = { tid: d.tid, at: now };
      const id = d.tid;
      setSel((s) => (s?.kind === "table" && s.id === id ? null : { kind: "table", id }));
    } else if (d.rid) {
      setSel({ kind: "rel", id: d.rid });
    } else {
      setSel(null);
    }
  };

  const onPointerCancel = () => {
    press.current = null;
    setLinkDrag(null);
    if (pendingDrag.current) commitDrag();
  };

  // ---- Commands ---------------------------------------------------------------------------------

  const refOf = (id: string) => {
    const b = boxById.get(id);
    return b && model ? tableRef(model, b.table) : null;
  };

  const viewDdl = async (id: string) => {
    const ref = refOf(id);
    if (!ref) return;
    try {
      const text = await api.erTableDdl(tab.connId, ref);
      await showDdlText({ title: tr("er.ddl", { full: boxById.get(id)?.full ?? ref.name }), text });
    } catch (e) {
      await confirmAction({ title: tr("er.couldntReadDDL"), message: toDbError(e).message, confirmLabel: tr("common.close") });
    }
  };

  const centreDiagram = (id: string) => {
    const ref = refOf(id);
    if (ref) useTabs.getState().openEr(tab.connId, ref.database, model?.kind === "postgres" ? (ref.schema ?? null) : null, ref);
  };

  // ---- Virtual relations ------------------------------------------------------------------------

  const keyOf = (id: string): ErTableKey | null => {
    const b = boxById.get(id) ?? null;
    const t = b?.table ?? model?.tables.find((x) => tableId(x) === id);
    return t ? { schema: t.schema, name: t.name } : null;
  };

  /** Keeps every table where it is now, so a new or removed relation does not re-run the layout. */
  const pinAll = () => {
    dirty.current = true;
    setManual(Object.fromEntries(boxes.map((b) => [b.id, pos.get(b.id) ?? { x: 0, y: 0 }])));
  };

  const applySet = (set: VirtualSet, message: string) => {
    // JOIN completion and 跳到关联行 read the virtual relations again.
    useConnections.getState().forgetLinks(tab.connId, tab.database);
    void useConnections.getState().loadLinks(tab.connId, tab.database);
    pinAll();
    setVset(set);
    setNotice(message);
  };

  const saveVirtual = async (r: VirtualRelation): Promise<string | null> => {
    if (!model) return tr("er.noTableStructure");
    const dup = sameLink(model.relations, r);
    if (dup) return tr("er.foreignKeyAlreadyExistsDatabase", { nameText: dup.name ? tr("er.nameInParens", { name: dup.name }) : "" });
    try {
      const set = await api.vrelSave(tab.connId, tab.database, r);
      applySet(set, r.id ? tr("er.virtualRelationSaved") : tr("er.virtualRelationAddedOnlyMac"));
      if (!r.id) {
        const added = set.relations.find((x) => signature(x) === signature(r));
        if (added) setSel({ kind: "rel", id: added.id });
      }
      return null;
    } catch (e) {
      return toDbError(e).message;
    }
  };

  const deleteVirtual = async (id: string) => {
    const r = vset?.relations.find((x) => x.id === id);
    if (!r) return;
    const ok = await confirmAction({
      title: tr("er.deleteVirtualRelation"),
      message: r.note ? tr("er.note", { note: r.note }) : tr("er.onlyRelationSavedMacDeleted"),
      detail: `${label(r.from)}.${r.fromColumns.join(", ")} → ${label(r.to)}.${r.toColumns.join(", ")}`,
      confirmLabel: tr("users.deleteVerb"),
      tone: "danger",
    });
    if (!ok) return;
    try {
      applySet(await api.vrelDelete(tab.connId, tab.database, id), tr("er.virtualRelationDeleted"));
      setSel((s) => (s?.kind === "rel" && s.id === id ? null : s));
    } catch (e) {
      setNotice(toDbError(e).message);
    }
  };

  const confirmSuggestion = async (r: Relation) => {
    const err = await saveVirtual(toVirtual(r));
    if (err) setNotice(err);
    setPreview(null);
  };

  const confirmAll = async () => {
    let set: VirtualSet | null = null;
    for (const r of suggested) {
      try {
        set = await api.vrelSave(tab.connId, tab.database, toVirtual(r));
      } catch {
        // A duplicate or invalid one: skip it.
      }
    }
    if (set) applySet(set, tr("er.confirmedSuggestions", { suggestedCount: suggested.length }));
  };

  const dismiss = async (sigs: string[], dismissed: boolean) => {
    try {
      setVset(await api.vrelDismiss(tab.connId, tab.database, sigs, dismissed));
      setPreview(null);
    } catch (e) {
      setNotice(toDbError(e).message);
    }
  };

  /** A link dragged from one column to another (or a click on a handle: only the start). */
  const startLink = (a: ColRef, b: ColRef | null) => {
    if (!model) return;
    const ka = keyOf(a.tid);
    if (!ka) return;
    if (!b) {
      setVdialog({ id: "", from: ka, fromColumns: [a.col], to: ka, toColumns: [""], note: "" });
      return;
    }
    const kb = keyOf(b.tid);
    if (!kb) return;
    const swapped = linkDirection(model, { table: a.tid, column: a.col }, { table: b.tid, column: b.col }) === "swapped";
    const [f, t, fk, tk] = swapped ? [b, a, kb, ka] : [a, b, ka, kb];
    setVdialog({ id: "", from: fk, fromColumns: [f.col], to: tk, toColumns: [t.col], note: "" });
  };

  const editVirtual = (id: string) => {
    const r = vset?.relations.find((x) => x.id === id);
    if (r) setVdialog({ ...r });
  };

  const addVirtualFor = (tid: string | null, col: string | null) => {
    const k = tid ? keyOf(tid) : model?.tables[0] ? { schema: model.tables[0].schema, name: model.tables[0].name } : null;
    if (!k) return;
    setVdialog({ id: "", from: k, fromColumns: [col ?? ""], to: { schema: k.schema, name: "" }, toColumns: [""], note: "" });
  };

  const mermaidText = () =>
    view && model
      ? mermaid(view, {
          mode: options.mode,
          label,
          title: `${tab.database}${tab.schema ? `.${tab.schema}` : ""}${tab.focus ? tr("er.centered", { focus: tab.focus }) : ""}`,
        })
      : "";

  const doExport = async (kind: ExportKind) => {
    setExportOpen(false);
    if (!view || !model || boxes.length === 0) return;
    const focusName = tab.focus ? (boxById.get(tab.focus)?.table.name ?? tab.focus) : null;
    const path = await pickExportPath(kind, exportBaseName(tab.database, tab.schema, focusName)).catch(() => null);
    if (!path) return;
    try {
      if (kind === "mermaid") {
        await saveExport(path, { text: mermaidText() });
      } else {
        // Drawn again without selection, search marks or bars, in the light palette.
        flushSync(() => setExporting(true));
        let text: string;
        try {
          const svg = svgRef.current!;
          const bb = sceneRef.current?.getBBox();
          const b = contentRef.current;
          const area = bb ? bounds([b, { x: bb.x, y: bb.y, w: bb.width, h: bb.height }]) : b;
          text = svgDocument(svg, area, LIGHT.canvas);
        } finally {
          setExporting(false);
        }
        if (kind === "svg") await saveExport(path, { text });
        else {
          setNotice(tr("er.generatingPNG"));
          const png = await pngBase64(text);
          await saveExport(path, { base64: png.base64 });
          setNotice(tr("er.exportedPNG", { width: png.width, height: png.height, path }));
          return;
        }
      }
      setNotice(tr("er.exported", { path }));
    } catch (e) {
      setNotice(null);
      await confirmAction({ title: tr("er.exportFailed"), message: e instanceof Error ? e.message : toDbError(e).message, confirmLabel: tr("common.close") });
    }
  };

  const copyMermaid = async () => {
    setExportOpen(false);
    const text = mermaidText();
    if (!text) return;
    await copyText(text);
    setNotice(tr("er.mermaidTextCopied"));
  };

  useEffect(
    () =>
      registerTabActions(tab.id, {
        refresh: () => void load(false),
        exportData: () => setExportOpen(true),
      }),
    [tab.id, load],
  );

  // Keys of the diagram (while its tab is in front).
  const keysRef = useRef<(e: KeyboardEvent) => void>(() => {});
  keysRef.current = (e: KeyboardEvent) => {
    if (document.querySelector('[role="dialog"]')) return;
    const inField = e.target instanceof HTMLElement && !!e.target.closest("input, textarea, select");
    if (onlyCmd(e)) {
      if (e.code === "KeyF") {
        e.preventDefault();
        searchRef.current?.focus();
        searchRef.current?.select();
        return;
      }
      if (inField) return;
      const modes: Record<string, ErMode> = { Digit1: "all", Digit2: "keys", Digit3: "names" };
      if (e.code === "KeyL") setVpanel((o) => !o);
      else if (e.code === "Digit0") fit();
      else if (e.code === "Equal") zoomCentre(1.25);
      else if (e.code === "Minus") zoomCentre(1 / 1.25);
      else if (modes[e.code]) setOption("mode", modes[e.code]);
      else return;
      e.preventDefault();
      return;
    }
    if (e.key === "Escape" && !inField && !e.metaKey) {
      setSel(null);
      setLinkDrag(null);
      setExportOpen(false);
    }
  };
  useEffect(() => {
    if (!active) return;
    const onKey = (e: KeyboardEvent) => keysRef.current(e);
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [active]);

  // Search: the first match comes to the middle; ↵ goes to the next one.
  useEffect(() => {
    if (matches.length === 0) return;
    setMatchAt(0);
    const t = window.setTimeout(() => centreOn(matches[0]), 200);
    return () => window.clearTimeout(t);
    // Only when the query changes, not when the matches move.
  }, [search]);

  const nextMatch = (step: number) => {
    if (matches.length === 0) return;
    const i = (matchAt + step + matches.length) % matches.length;
    setMatchAt(i);
    setSel({ kind: "table", id: matches[i] });
    centreOn(matches[i]);
  };

  // ---- Rendering ------------------------------------------------------------------------------

  const boxState = (id: string): BoxState => {
    if (!lit) return "normal";
    if (shownSel?.kind === "table" && shownSel.id === id) return "selected";
    return lit.tables.has(id) ? "near" : "dim";
  };
  const edgeState = (id: string): EdgeState => (!lit ? "normal" : lit.rels.has(id) ? "hi" : "dim");
  const orderedEdges = lit ? [...edges.filter((e) => !lit.rels.has(e.rel.id)), ...edges.filter((e) => lit.rels.has(e.rel.id))] : edges;
  const showMini = boxes.length >= MINIMAP_AT;
  const pad = 80;
  const area = { x: content.x - pad, y: content.y - pad, w: content.w + pad * 2, h: content.h + pad * 2 };
  const kindLabel = model?.kind === "postgres" ? "PostgreSQL" : model?.kind === "mysql" ? "MySQL" : "SQLite";

  // Link handles on the hovered column row, and the line being dragged to another column.
  const rowAt = (ref: ColRef) => {
    const b = boxById.get(ref.tid);
    const p = pos.get(ref.tid);
    const row = b ? b.cols.findIndex((c) => c.name === ref.col) : -1;
    return b && p && row >= 0 ? { b, p, row, y: p.y + rowY(row) } : null;
  };
  const linkLayer = (() => {
    if (linkDrag) {
      const o = rowAt(linkDrag.from);
      if (!o) return null;
      const right = linkDrag.x > o.p.x + o.b.w / 2;
      const ox = right ? o.p.x + o.b.w : o.p.x;
      const t = linkDrag.over ? rowAt(linkDrag.over) : null;
      return (
        <g style={{ pointerEvents: "none" }}>
          {t && (
            <rect x={t.p.x + 1} y={t.p.y + HEADER_H + 3 + t.row * ROW_H} width={t.b.w - 2} height={ROW_H} fill={pal.virtual} opacity={0.22} />
          )}
          <rect x={o.p.x + 1} y={o.p.y + HEADER_H + 3 + o.row * ROW_H} width={o.b.w - 2} height={ROW_H} fill={pal.virtual} opacity={0.16} />
          <path d={`M${ox},${o.y}L${linkDrag.x},${linkDrag.y}`} stroke={pal.virtual} strokeWidth={1.75} strokeDasharray="7 4" fill="none" />
          <circle cx={ox} cy={o.y} r={4} fill={pal.virtual} />
          <circle cx={linkDrag.x} cy={linkDrag.y} r={3.5} fill={t ? pal.virtual : pal.canvas} stroke={pal.virtual} strokeWidth={1.5} />
        </g>
      );
    }
    if (!hoverRow || drag) return null;
    const h = rowAt(hoverRow);
    if (!h) return null;
    return (
      <g>
        {[h.p.x + h.b.w, h.p.x].map((x) => (
          <g key={x} data-link="1" data-link-tid={hoverRow.tid} data-link-col={hoverRow.col} style={{ cursor: "crosshair" }}>
            <title>{tr("er.dragColumnAnotherTableAdd")}</title>
            <circle cx={x} cy={h.y} r={9} fill="transparent" />
            <circle cx={x} cy={h.y} r={4.5} fill={pal.box} stroke={pal.virtual} strokeWidth={1.75} />
          </g>
        ))}
      </g>
    );
  })();

  return (
    <div className="flex h-full flex-col">
      <Toolbar
        tab={tab}
        options={options}
        setOption={setOption}
        search={search}
        setSearch={setSearch}
        searchRef={searchRef}
        matches={matches.length}
        matchAt={matchAt}
        nextMatch={nextMatch}
        canReset={Object.keys(manual).length > 0}
        resetLayout={resetLayout}
        refresh={() => void load(false)}
        loading={loading}
        exportOpen={exportOpen}
        setExportOpen={setExportOpen}
        doExport={(k) => void doExport(k)}
        copyMermaid={() => void copyMermaid()}
        disabled={!model || boxes.length === 0}
        vpanel={vpanel}
        toggleVpanel={() => setVpanel((o) => !o)}
        virtualCount={vrel.relations.length}
        suggestionCount={suggested.length}
      />
      <ContextMenu>
        <ContextMenuTrigger asChild>
          <div
            ref={host}
            className="relative min-h-0 flex-1 cursor-grab touch-none overflow-hidden select-none active:cursor-grabbing"
            style={{ background: pal.canvas }}
            onPointerDown={onPointerDown}
            onPointerMove={onPointerMove}
            onPointerUp={onPointerUp}
            onPointerCancel={onPointerCancel}
            onPointerLeave={() => {
              setHoverRow(null);
              hoverKey.current = "";
              window.clearTimeout(hoverTimer.current);
              setHover(null);
            }}
            onContextMenu={(e) => {
              const t = e.target as Element;
              const tid = t.closest("[data-tid]")?.getAttribute("data-tid") ?? null;
              const col = tid ? (t.closest("[data-col]")?.getAttribute("data-col") ?? null) : null;
              const rid = tid ? null : (t.closest("[data-rid]")?.getAttribute("data-rid") ?? null);
              setMenu({ tid, col, rid: rid && relById.has(rid) ? rid : null });
              if (tid) setSel({ kind: "table", id: tid });
              else if (rid) setSel({ kind: "rel", id: rid });
            }}
          >
            <div ref={layer} className="absolute top-0 left-0" style={{ transformOrigin: "0 0" }}>
              {boxes.length > 0 && (
                <svg
                  ref={svgRef}
                  width={area.w}
                  height={area.h}
                  viewBox={`${area.x} ${area.y} ${area.w} ${area.h}`}
                  fontFamily={FONT}
                  style={{ position: "absolute", left: area.x, top: area.y, overflow: "visible" }}
                >
                  <g ref={sceneRef}>
                    <Frames frames={frames} label={groupLabel} pal={pal} />
                    {orderedEdges.map((e) => (
                      <EdgeView key={e.rel.id} rel={e.rel} pts={e.pts} fromDir={e.fromDir} toDir={e.toDir} state={edgeState(e.rel.id)} pal={pal} />
                    ))}
                    {boxes.map((b) => {
                      const p = pos.get(b.id) ?? { x: 0, y: 0 };
                      return (
                        <TableBox
                          key={b.id}
                          box={b}
                          x={p.x}
                          y={p.y}
                          state={boxState(b.id)}
                          match={matchSet.has(b.id)}
                          hiCols={lit?.cols.get(b.id) ?? ""}
                          lod={lod}
                          pal={pal}
                        />
                      );
                    })}
                    {!exporting && !lod && linkLayer}
                  </g>
                </svg>
              )}
            </div>

            {/* States without a diagram. */}
            {!model && loading && (
              <Centered>
                <Loader2 className="size-4 animate-spin" /> {tr("er.readingTableStructure")}</Centered>
            )}
            {error && !loading && (
              <Centered>
                <div className="text-center" style={{ maxWidth: 420 }}>
                  <div className="mb-1 font-medium text-destructive">{tr("er.couldntReadTableStructure")}</div>
                  <div className="mb-3 text-xs break-words text-muted-foreground">{error.message}</div>
                  <Button variant="secondary" size="sm" onClick={() => void load(!model)}>
                    <RefreshCw /> {tr("er.retry")}</Button>
                </div>
              </Centered>
            )}
            {model && !error && view && boxes.length === 0 && (
              <Centered>
                <div className="text-center text-muted-foreground">
                  {view.missingFocus ? (
                    <>
                      <div className="mb-3">{tr("er.tableNoLongerExistsMay", { focus: tab.focus })}</div>
                      <Button variant="secondary" size="sm" onClick={() => useTabs.getState().openEr(tab.connId, tab.database, null)}>
                        {tr("er.showWholeDatabase")}</Button>
                    </>
                  ) : model.tables.length === 0 ? (
                    tr("er.noTablesHereYet")
                  ) : (
                    tr("er.noTablesShowTablesWithout")
                  )}
                </div>
              </Centered>
            )}

            {/* Notes from the backend (views, partitions…), top left. */}
            {model && !error && (model.notes.length > 0 || (view?.missingFocus && boxes.length > 0)) && (
              <div data-ui className="pointer-events-none absolute left-2 space-y-0.5 text-[11px] text-faint-foreground" style={{ top: 8, maxWidth: "60%" }}>
                {model.notes.map((n) => (
                  <div key={n}>{n}</div>
                ))}
              </div>
            )}

            {/* Selected relation / table. */}
            {selRel && model && (
              <Panel
                panelRef={panelEl}
                onClose={() => setSel(null)}
                title={selRel.virtual ? tr("er.virtualRelation") : selRel.inferred ? tr("er.inferredRelationSuggestion") : selRel.name || tr("er.foreignKeyUnnamed")}
                icon={selRel.virtual ? <Spline /> : <Crosshair />}
              >
                <div className="mb-2 text-muted-foreground">
                  {label(selRel.from)} → {label(selRel.to)}
                </div>
                <div className="mb-2 space-y-0.5 font-mono text-[11px]">
                  {selRel.fromColumns.map((c, i) => (
                    <div key={c} className="truncate">
                      {c} <span className="text-faint-foreground">→</span> {label(selRel.to)}.{selRel.toColumns[i] ?? "?"}
                    </div>
                  ))}
                </div>
                <div className="mb-1.5">{cardinalityText(selRel)}</div>
                {selRel.virtual ? (
                  <>
                    <NoteEditor
                      rel={selRel}
                      onSave={(note) => {
                        const r = vset?.relations.find((x) => x.id === selRel.id);
                        if (r) void saveVirtual({ ...r, note }).then((err) => err && setNotice(err));
                      }}
                    />
                    <div className="mb-2 text-muted-foreground">{tr("er.relationAddedHandMacDatabase")}</div>
                    <div className="flex flex-wrap gap-1">
                      <Button variant="secondary" size="sm" onClick={() => editVirtual(selRel.id)}>
                        <Spline /> {tr("er.edit")}</Button>
                      <Button variant="secondary" size="sm" onClick={() => void deleteVirtual(selRel.id)}>
                        <Trash2 /> {tr("er.delete")}</Button>
                    </div>
                  </>
                ) : selRel.inferred ? (
                  <>
                    <div className="mb-2 text-muted-foreground">{tr("er.databaseHasNoSuchForeign")}</div>
                    <div className="flex flex-wrap gap-1">
                      <Button variant="secondary" size="sm" onClick={() => void confirmSuggestion(selRel)}>
                        {tr("er.confirmVirtualRelation")}</Button>
                      <Button variant="ghost" size="sm" onClick={() => void dismiss([signature(selRel)], true).then(() => setSel(null))}>
                        {tr("schemaDiff.ignore")}</Button>
                    </div>
                  </>
                ) : (
                  <div style={{ display: "grid", gridTemplateColumns: "auto 1fr", columnGap: 12, rowGap: 2 }}>
                    <span className="text-muted-foreground">ON DELETE</span>
                    <span className="font-mono text-[11px]">{ACTION_LABELS[selRel.onDelete]}</span>
                    <span className="text-muted-foreground">ON UPDATE</span>
                    <span className="font-mono text-[11px]">{ACTION_LABELS[selRel.onUpdate]}</span>
                  </div>
                )}
              </Panel>
            )}
            {selBox && model && !selRel && (
              <Panel panelRef={panelEl} onClose={() => setSel(null)} title={selBox.full} icon={<Table2 />}>
                {selBox.table.comment && <div className="mb-1.5 break-words">{selBox.table.comment}</div>}
                <div className="mb-2 text-muted-foreground">
                  {tr("er.columnsReferencesTablesReferencedTab", { columnsCount: selBox.table.columns.length, relations: linkCount(view!.relations, selBox.id, "out"), relations2: linkCount(view!.relations, selBox.id, "in"), outsideNote: selBox.table.external ? tr("er.not", { scopeWord: model.kind === "postgres" ? tr("er.schema") : tr("er.database") }) : "" })}
                </div>
                <div className="flex flex-wrap gap-1">
                  <Button variant="secondary" size="sm" onClick={() => openData(selBox.id)}>
                    <Table2 /> {tr("er.openTable")}</Button>
                  <Button variant="secondary" size="sm" onClick={() => refOf(selBox.id) && useTabs.getState().openDesign(tab.connId, refOf(selBox.id)!, false, tab.from)}>
                    <PencilRuler /> {tr("er.designTable")}</Button>
                  {tab.focus !== selBox.id && (
                    <Button variant="secondary" size="sm" onClick={() => centreDiagram(selBox.id)}>
                      <Crosshair /> {tr("er.centerTable")}</Button>
                  )}
                </div>
              </Panel>
            )}

            {vpanel && model && (
              <VirtualPanel
                virtual={vrel.relations}
                stale={vrel.stale}
                suggested={suggested}
                dismissedCount={vset?.dismissed.length ?? 0}
                label={label}
                onSelect={(id) => {
                  setSel({ kind: "rel", id });
                  const r = relById.get(id);
                  if (r) centreOn(tableId(r.from));
                }}
                onPreview={setPreview}
                onConfirm={(r) => void confirmSuggestion(r)}
                onConfirmAll={() => void confirmAll()}
                onDismiss={(r) => void dismiss([signature(r)], true)}
                onRestoreDismissed={() => void dismiss(vset?.dismissed ?? [], false)}
                onEdit={editVirtual}
                onDelete={(id) => void deleteVirtual(id)}
                onAdd={() => addVirtualFor(shownSel?.kind === "table" ? shownSel.id : null, null)}
                onClose={() => setVpanel(false)}
              />
            )}
            {vdialog && model && (
              // The dialog is portalled out of the canvas, but React still bubbles its events
              // here: without this the canvas would capture the pointer (and the button's
              // click) or open its own context menu.
              <div className="contents" onPointerDown={stop} onPointerUp={stop} onDoubleClick={stop} onContextMenu={stop} onWheel={stop}>
                <VirtualDialog
                  model={model}
                  initial={vdialog}
                  label={label}
                  onSave={saveVirtual}
                  onDelete={(id) => void deleteVirtual(id)}
                  onClose={() => setVdialog(null)}
                />
              </div>
            )}

            {hover && model && view && (
              <Tooltip hover={hover} box={boxById.get(hover.tid)} view={view} label={label} hostWidth={host.current?.clientWidth ?? 0} notes={notes} />
            )}

            {showMini && (
              <div
                data-ui
                className="absolute right-2 cursor-pointer overflow-hidden rounded-md border border-border shadow-popover"
                style={{ background: pal.canvas, bottom: 40, width: 184, height: 124 }}
                title={tr("er.minimapClickDragJumpThere")}
                onPointerDown={(e) => {
                  e.stopPropagation();
                  (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
                  jumpMini(e);
                }}
                onPointerMove={(e) => e.buttons === 1 && jumpMini(e)}
                onContextMenu={(e) => e.stopPropagation()}
              >
                <svg ref={miniSvg} width="100%" height="100%" viewBox={`${area.x} ${area.y} ${area.w} ${area.h}`} preserveAspectRatio="xMidYMid meet">
                  <MinimapBoxes boxes={boxes} pos={pos} frames={frames} pal={pal} selected={lit?.tables ?? null} />
                  <rect ref={miniRect} fill={pal.hi} fillOpacity={0.08} stroke={pal.hi} strokeWidth={1.5} vectorEffect="non-scaling-stroke" />
                </svg>
              </div>
            )}

            {boxes.length > 0 && (
              <div
                data-ui
                className="absolute right-2 bottom-2 flex items-center gap-0.5 rounded-md border border-border bg-popover p-0.5 shadow-popover"
                onPointerDown={(e) => e.stopPropagation()}
                onContextMenu={(e) => e.stopPropagation()}
              >
                <Button variant="ghost" size="icon-sm" title={tr("er.zoomOut")} onClick={() => zoomCentre(1 / 1.25)}>
                  <Minus />
                </Button>
                <span className="w-10 text-center text-[11px] text-muted-foreground tabular-nums">{Math.round(zoom * 100)}%</span>
                <Button variant="ghost" size="icon-sm" title={tr("er.zoom")} onClick={() => zoomCentre(1.25)}>
                  <Plus />
                </Button>
                <Button variant="ghost" size="icon-sm" title={tr("er.fitWindow")} onClick={fit}>
                  <Maximize2 />
                </Button>
              </div>
            )}
            {boxes.length > 0 && (
              <div className="pointer-events-none absolute bottom-2 left-2 truncate text-[10.5px] text-faint-foreground" style={{ maxWidth: "calc(100% - 200px)" }}>
                {tr("er.pkPrimaryKeyFKForeign", { kindLabel })}<span style={{ color: pal.virtual }}>{tr("er.virtualRelationLegend")}</span> {tr("er.dragDotBesideColumnHold")}</div>
            )}
          </div>
        </ContextMenuTrigger>
        <ContextMenuContent>
          {menuFor && boxById.get(menuFor) ? (
            <>
              <ContextMenuItem onSelect={() => openData(menuFor)}>
                <Table2 />
                {tr("sidebar.openTable")}</ContextMenuItem>
              <ContextMenuItem onSelect={() => refOf(menuFor) && useTabs.getState().openDesign(tab.connId, refOf(menuFor)!, false, tab.from)}>
                <PencilRuler />
                {tr("sidebar.designTable")}</ContextMenuItem>
              <ContextMenuItem onSelect={() => void viewDdl(menuFor)}>
                <FileCode2 />
                {tr("design.viewDDL")}</ContextMenuItem>
              <ContextMenuItem disabled={tab.focus === menuFor} onSelect={() => centreDiagram(menuFor)}>
                <Crosshair />
                {tr("er.centerOnThisTable")}</ContextMenuItem>
              <ContextMenuSeparator />
              <ContextMenuItem onSelect={() => addVirtualFor(menuFor, menu.col)}>
                <Spline />
                {menu.col ? tr("er.addVirtualRelation", { col: menu.col }) : tr("er.addVirtual")}
              </ContextMenuItem>
              <ContextMenuSeparator />
              <ContextMenuItem onSelect={() => void copyText(boxById.get(menuFor)!.table.name)}>{tr("er.copyTableName")}</ContextMenuItem>
            </>
          ) : menu.rid && relById.get(menu.rid)?.virtual ? (
            <>
              <ContextMenuItem onSelect={() => editVirtual(menu.rid!)}>
                <Spline />
                {tr("er.editVirtualRelation")}</ContextMenuItem>
              <ContextMenuItem onSelect={() => void deleteVirtual(menu.rid!)}>
                <Trash2 />
                {tr("er.deleteVirtual")}</ContextMenuItem>
            </>
          ) : menu.rid && relById.get(menu.rid)?.inferred ? (
            <>
              <ContextMenuItem onSelect={() => void confirmSuggestion(relById.get(menu.rid!)!)}>{tr("er.confirmVirtualRelation")}</ContextMenuItem>
              <ContextMenuItem onSelect={() => void dismiss([signature(relById.get(menu.rid!)!)], true)}>{tr("er.ignoreSuggestion")}</ContextMenuItem>
            </>
          ) : (
            <>
              <ContextMenuItem shortcut="⌘L" onSelect={() => setVpanel(true)}>
                <Spline />
                {tr("er.virtualRelationsSuggestions")}</ContextMenuItem>
              <ContextMenuItem onSelect={() => addVirtualFor(null, null)}>{tr("er.addVirtual")}</ContextMenuItem>
              <ContextMenuSeparator />
              <ContextMenuItem shortcut="⌘0" onSelect={fit}>
                <Maximize2 />
                {tr("explain.fitWindow")}</ContextMenuItem>
              <ContextMenuItem disabled={Object.keys(manual).length === 0} onSelect={resetLayout}>
                <RotateCcw />
                {tr("er.resetLayout")}</ContextMenuItem>
              <ContextMenuSeparator />
              <ContextMenuItem disabled={boxes.length === 0} onSelect={() => void doExport("png")}>
                <Download />
                {tr("er.exportPNG")}</ContextMenuItem>
              <ContextMenuItem disabled={boxes.length === 0} onSelect={() => void doExport("svg")}>
                {tr("er.exportSVG")}</ContextMenuItem>
              <ContextMenuItem disabled={boxes.length === 0} onSelect={() => void doExport("mermaid")}>
                {tr("er.exportMermaid")}</ContextMenuItem>
              <ContextMenuItem disabled={boxes.length === 0} onSelect={() => void copyMermaid()}>
                {tr("er.copyMermaid")}</ContextMenuItem>
            </>
          )}
        </ContextMenuContent>
      </ContextMenu>
    </div>
  );

  function jumpMini(e: React.PointerEvent) {
    const svg = miniSvg.current;
    const el = host.current;
    const ctm = svg?.getScreenCTM();
    if (!svg || !el || !ctm) return;
    const p = new DOMPoint(e.clientX, e.clientY).matrixTransform(ctm.inverse());
    const k = v.current.k;
    v.current = { k, x: el.clientWidth / 2 - p.x * k, y: el.clientHeight / 2 - p.y * k };
    apply();
  }
}

/** Other tables this one references (`out`) or is referenced by (`in`). */
function linkCount(relations: Relation[], id: string, dir: "in" | "out"): number {
  const other = new Set<string>();
  for (const r of relations) {
    const from = tableId(r.from);
    const to = tableId(r.to);
    if (dir === "out" && from === id && to !== id) other.add(to);
    if (dir === "in" && to === id && from !== id) other.add(from);
  }
  return other.size;
}

function Centered({ children }: { children: React.ReactNode }) {
  return <div className="absolute inset-0 flex items-center justify-center gap-2 text-[13px] text-muted-foreground">{children}</div>;
}

function Panel({
  title,
  icon,
  onClose,
  children,
  panelRef,
}: {
  title: string;
  icon: React.ReactNode;
  onClose: () => void;
  children: React.ReactNode;
  panelRef: React.RefObject<HTMLDivElement>;
}) {
  return (
    <div
      ref={panelRef}
      data-ui
      className="selectable absolute right-2 cursor-default rounded-lg border border-border bg-popover p-3 text-xs text-popover-foreground shadow-popover"
      style={{ top: 8, width: 300 }}
      onPointerDown={(e) => e.stopPropagation()}
      onContextMenu={(e) => e.stopPropagation()}
    >
      <div className="mb-1.5 flex items-center gap-1.5">
        <span className="text-muted-foreground [&_svg]:size-3.5">{icon}</span>
        <span className="min-w-0 flex-1 truncate text-[13px] font-semibold" title={title}>
          {title}
        </span>
        <button className="rounded p-0.5 text-muted-foreground hover:bg-hover hover:text-foreground" title={tr("conn.closeEsc")} onClick={onClose}>
          <X className="size-3.5" />
        </button>
      </div>
      {children}
    </div>
  );
}

/** Comments (and what the box had to cut) of the table / column under the pointer. */
function Tooltip({
  hover,
  box,
  view,
  label,
  hostWidth,
  notes,
}: {
  hover: Hover;
  box: SceneBox | undefined;
  view: { relations: Relation[] };
  label: (k: ErTableKey) => string;
  hostWidth: number;
  notes?: BriefIndex | null;
}) {
  if (!box) return null;
  let body: React.ReactNode = null;
  const noted = notes?.table(box.table.schema ?? null, box.table.name);
  if (!hover.col) {
    // The header: its notes and comment, or the whole name when the box had to cut it.
    const cut = fitWidth(box.label, box.w - BOX_PAD * 2 - 16, (s) => textWidth(s, 12.5, true)) !== box.label;
    const text = firstLines(noted?.text, 3, 240);
    if (!box.table.comment && !cut && !text) return null;
    body = (
      <>
        <div className="font-semibold">{box.full}</div>
        {text && <div className="mt-0.5 whitespace-pre-wrap">{text}</div>}
        {box.table.comment && box.table.comment !== text && <div className="mt-0.5 whitespace-pre-wrap text-muted-foreground">{box.table.comment}</div>}
      </>
    );
  } else {
    const c = box.table.columns.find((x) => x.name === hover.col);
    if (!c) return null;
    const refs = view.relations.filter((r) => tableId(r.from) === box.id && r.fromColumns.includes(c.name));
    const cut = rowText(c, box.w).cut;
    const note = noted?.columns?.find((x) => x.name === c.name)?.summary;
    if (!c.comment && refs.length === 0 && !cut && !note) return null;
    const flags = [c.pk && tr("dataDiff.primaryKey"), c.fk && tr("er.foreignKey"), c.unique && tr("design.unique"), c.nullable ? tr("er.nullable") : tr("er.notNull")].filter(Boolean).join(" · ");
    body = (
      <>
        <div className="flex items-baseline gap-2">
          <span className="font-semibold break-all">{c.name}</span>
          <span className="font-mono text-[11px] break-all text-muted-foreground">{c.dataType}</span>
        </div>
        <div className="text-muted-foreground">{flags}</div>
        {refs.map((r) => (
          <div key={r.id} className="truncate">
            → {label(r.to)}.{r.toColumns[r.fromColumns.indexOf(c.name)] ?? "?"}
            {r.inferred ? tr("er.inferredInline") : ""}
          </div>
        ))}
        {note && <div className="mt-1 whitespace-pre-wrap">{note}</div>}
        {c.comment && c.comment !== note && <div className="mt-1 whitespace-pre-wrap text-muted-foreground">{c.comment}</div>}
      </>
    );
  }
  const left = Math.min(hover.x + 14, Math.max(8, hostWidth - 288));
  return (
    <div
      data-ui
      className="pointer-events-none absolute z-10 rounded-md border border-border bg-popover px-2.5 py-1.5 text-xs text-popover-foreground shadow-popover"
      style={{ left, top: hover.y + 16, maxWidth: 280 }}
    >
      {body}
    </div>
  );
}

function Toolbar({
  tab,
  options,
  setOption,
  search,
  setSearch,
  searchRef,
  matches,
  matchAt,
  nextMatch,
  canReset,
  resetLayout,
  refresh,
  loading,
  exportOpen,
  setExportOpen,
  doExport,
  copyMermaid,
  disabled,
  vpanel,
  toggleVpanel,
  virtualCount,
  suggestionCount,
}: {
  tab: ErTab;
  options: ErOptions;
  setOption: <K extends keyof ErOptions>(k: K, v: ErOptions[K]) => void;
  search: string;
  setSearch: (s: string) => void;
  searchRef: React.RefObject<HTMLInputElement>;
  matches: number;
  matchAt: number;
  nextMatch: (step: number) => void;
  canReset: boolean;
  resetLayout: () => void;
  refresh: () => void;
  loading: boolean;
  exportOpen: boolean;
  setExportOpen: (o: boolean) => void;
  doExport: (k: ExportKind) => void;
  copyMermaid: () => void;
  disabled: boolean;
  vpanel: boolean;
  toggleVpanel: () => void;
  virtualCount: number;
  suggestionCount: number;
}) {
  const modes: ErMode[] = ["all", "keys", "names"];
  const exportRef = useRef<HTMLDivElement>(null);
  const exportRect = exportOpen ? exportRef.current?.getBoundingClientRect() : undefined;
  return (
    <div className="flex h-9 shrink-0 items-center gap-2.5 overflow-x-auto border-b border-border px-2 [scrollbar-width:none]">
      <div role="tablist" className="flex h-6 shrink-0 items-center gap-px rounded-md bg-muted p-[2px]">
        {modes.map((m, i) => (
          <button
            key={m}
            role="tab"
            aria-selected={options.mode === m}
            title={`${MODE_LABELS[m]} (${keys(`⌘${i + 1}`)})`}
            onClick={() => setOption("mode", m)}
            className={cn(
              "flex h-[20px] items-center rounded-[4px] px-2 text-xs whitespace-nowrap text-muted-foreground",
              options.mode === m ? "bg-background text-foreground shadow-[0_0.5px_2px_rgba(0,0,0,0.15)]" : "hover:text-foreground",
            )}
          >
            {MODE_LABELS[m]}
          </button>
        ))}
      </div>
      <label className="flex shrink-0 cursor-pointer items-center gap-1.5 text-xs whitespace-nowrap" title={tr("er.relationsGuessedColumnNamesLike")}>
        <Toggle id={`${tab.id}-inferred`} checked={options.inferred} onChange={(v) => setOption("inferred", v)} />
        {tr("er.showInferredRelations")}</label>
      <label className="flex shrink-0 cursor-pointer items-center gap-1.5 text-xs whitespace-nowrap" title={tr("er.dontDrawTablesWithoutAny")}>
        <Toggle id={`${tab.id}-isolated`} checked={options.hideIsolated} onChange={(v) => setOption("hideIsolated", v)} />
        {tr("er.hideIsolatedTables")}</label>
      {tab.focus && (
        <div className="flex shrink-0 items-center gap-0.5 text-xs whitespace-nowrap" title={tr("er.howManyLevelsRelationsFollow")}>
          <span className="mr-1 text-muted-foreground">{tr("er.depth")}</span>
          <Button variant="ghost" size="icon-sm" disabled={options.depth <= 1} onClick={() => setOption("depth", options.depth - 1)} title={tr("er.oneLevelLess")}>
            <Minus />
          </Button>
          <span className="w-4 text-center tabular-nums">{options.depth}</span>
          <Button variant="ghost" size="icon-sm" disabled={options.depth >= MAX_DEPTH} onClick={() => setOption("depth", options.depth + 1)} title={tr("er.oneLevelMore")}>
            <Plus />
          </Button>
        </div>
      )}
      <Button
        variant="ghost"
        size="sm"
        className={cn("shrink-0", vpanel && "bg-active")}
        onClick={toggleVpanel}
        title={tr("er.virtualRelationsRelationsAddedHand")}
      >
        <Spline /> {tr("er.virtualRelations")}{virtualCount > 0 && <span className="text-muted-foreground tabular-nums">{virtualCount}</span>}
        {suggestionCount > 0 && (
          <span className="rounded-full bg-primary/15 px-1.5 text-[10.5px] leading-4 text-primary tabular-nums" title={tr("er.suggestions", { suggestionCount })}>
            {tr("er.suggestioncount", { suggestionCount })}</span>
        )}
      </Button>
      <div className="ml-auto flex shrink-0 items-center gap-1">
        <div className="relative flex items-center">
          <Search className="pointer-events-none absolute size-3 text-muted-foreground" style={{ left: 6 }} />
          <input
            ref={searchRef}
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                nextMatch(e.shiftKey ? -1 : 1);
              } else if (e.key === "Escape") {
                e.preventDefault();
                setSearch("");
                (e.target as HTMLInputElement).blur();
              }
            }}
            placeholder={tr("er.searchTablesF")}
            spellCheck={false}
            className="h-6 rounded-md border border-input-border bg-input pl-5 text-xs outline-none focus:border-primary"
            style={{ width: 150, paddingRight: 48 }}
          />
          {search && (
            <span className="pointer-events-none absolute right-1.5 text-[10.5px] text-muted-foreground tabular-nums">
              {matches ? `${matchAt + 1}/${matches}` : tr("common.none")}
            </span>
          )}
        </div>
        <Button variant="ghost" size="sm" disabled={!canReset} onClick={resetLayout} title={tr("er.forgetDraggedPositionsLayOut")}>
          <RotateCcw /> {tr("er.resetLayoutInline")}</Button>
        <Button variant="ghost" size="icon-sm" onClick={refresh} title={tr("er.reloadTableStructureR")} disabled={loading}>
          <RefreshCw className={cn(loading && "animate-spin")} />
        </Button>
        <div ref={exportRef}>
          <Button variant="ghost" size="sm" disabled={disabled} onClick={() => setExportOpen(!exportOpen)} title={tr("er.exportE")}>
            <Download /> {tr("er.export")}</Button>
          {exportOpen && (
            <>
              <div className="fixed inset-0 z-40" onPointerDown={() => setExportOpen(false)} />
              {/* Fixed, because the toolbar scrolls sideways and would clip an absolute menu. */}
              <div
                className="fixed z-50 rounded-md border border-border bg-popover p-1 text-[13px] text-popover-foreground shadow-popover"
                style={{ top: (exportRect?.bottom ?? 72) + 4, right: Math.max(8, window.innerWidth - (exportRect?.right ?? window.innerWidth - 8)), width: 180 }}
              >
                {(
                  [
                    [tr("er.pngImageHighResolution"), () => doExport("png")],
                    [tr("er.svgImage"), () => doExport("svg")],
                    [tr("er.mermaidText"), () => doExport("mermaid")],
                    [tr("er.copyMermaidText"), copyMermaid],
                  ] as const
                ).map(([l, fn]) => (
                  <button key={l} className="flex w-full items-center rounded px-2 py-1 text-left hover:bg-hover" onClick={fn}>
                    {l}
                  </button>
                ))}
              </div>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
