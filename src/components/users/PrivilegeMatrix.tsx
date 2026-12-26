// The privilege matrix: objects down, privileges across, one principal. Click a cell to cycle
// none → granted → granted WITH GRANT OPTION (where the kind has it). A group row's cells set
// the privilege on every object of the group (这个 schema 下所有表的 SELECT). Rows are
// windowed: only the visible ones are rendered (thousands of objects).
import {
  Braces,
  Check,
  ChevronDown,
  ChevronRight,
  Columns3,
  Database,
  Eye,
  FolderTree,
  Globe,
  Hash,
  Loader2,
  Search,
  SquareFunction,
  Table2,
} from "lucide-react";
import { memo, type ReactNode, useEffect, useMemo, useRef, useState } from "react";

import { Input } from "@/components/ui/input";
import type { DbKind } from "@/lib/types";
import {
  type CellRef,
  type CellState,
  columnRef,
  columnsFor,
  currentState,
  type DbObject,
  isEdited,
  KIND_LABEL,
  type MatrixRow,
  matrixGroups,
  matrixRows,
  nextState,
  type ObjectCatalog,
  type ObjKind,
  objKey,
  type Pending,
  type PrincipalKey,
  publicHas,
  setCell,
  setCells,
  shownState,
} from "@/lib/users";
import { cn } from "@/lib/utils";
import { tr, trx } from "@/i18n";

const ROW_H = 24;
const NAME_W = 300;
const COL_W = 68;
/** Kinds whose rows a group cell changes (not the database / schema itself). */
const BULK_KINDS: ObjKind[] = ["table", "view", "sequence", "function", "procedure", "collection"];

const ICONS: Partial<Record<ObjKind, typeof Table2>> = {
  global: Globe,
  database: Database,
  schema: FolderTree,
  table: Table2,
  view: Eye,
  sequence: Hash,
  function: SquareFunction,
  procedure: SquareFunction,
  column: Columns3,
  collection: Braces,
};

export interface MatrixPrincipal {
  id: string;
  key: PrincipalKey;
  role: boolean;
}

interface Props {
  kind: DbKind;
  catalog: ObjectCatalog;
  principal: MatrixPrincipal;
  pending: Pending;
  onPending: (fn: (p: Pending) => Pending) => void;
  canEdit: boolean;
  /** Table → its columns, once loaded. */
  expanded: Record<string, string[] | undefined>;
  loadingColumns: Set<string>;
  onToggleColumns: (o: DbObject) => void;
  toolbar?: ReactNode;
}

export function PrivilegeMatrix({ kind, catalog, principal, pending, onPending, canEdit, expanded, loadingColumns, onToggleColumns, toolbar }: Props) {
  const [search, setSearch] = useState("");
  const [kinds, setKinds] = useState<Set<ObjKind> | null>(null);
  const [onlyGranted, setOnlyGranted] = useState(false);
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  const pid = principal.id;

  const presentKinds = useMemo(() => {
    const s: ObjKind[] = [];
    for (const o of catalog.objects) if (o.kind && !s.includes(o.kind)) s.push(o.kind);
    return s;
  }, [catalog]);

  const groups = useMemo(() => {
    let g = matrixGroups(catalog, search, kinds);
    if (onlyGranted) {
      const has = (o: DbObject) => {
        const cols = columnsFor(catalog, o.kind ?? "global")?.privileges ?? [];
        return (
          cols.some((p) => shownState(pending, pid, { object: o, privilege: p }, currentState(o, pid, p)) > 0) ||
          (o.columns ?? []).some((c) => c.acl.some((a) => a.grantee === pid))
        );
      };
      g = g.map((x) => ({ ...x, objects: x.objects.filter(has) })).filter((x) => x.objects.length > 0);
    }
    return g;
  }, [catalog, search, kinds, onlyGranted, pending, pid]);

  // Many objects: groups start collapsed (except a lone one) so the first paint stays small.
  const big = catalog.objects.length > 400;
  const firstCollapse = useRef<string | null>(null);
  useEffect(() => {
    const sig = `${catalog.database}|${catalog.objects.length}`;
    if (firstCollapse.current === sig) return;
    firstCollapse.current = sig;
    if (big) setCollapsed(new Set(matrixGroups(catalog, "", null).map((g) => g.id).filter((id) => id !== "")));
    else setCollapsed(new Set());
  }, [catalog, big]);
  // Searching opens the groups that match.
  const effectiveCollapsed = search.trim() ? new Set<string>() : collapsed;

  const rows = useMemo(() => matrixRows(groups, effectiveCollapsed, expanded), [groups, effectiveCollapsed, expanded]);

  // Columns: the privileges of the kinds on screen, in catalog order.
  const columns = useMemo(() => {
    const shown = new Set<ObjKind>();
    for (const g of groups) for (const o of g.objects) if (o.kind) shown.add(o.kind);
    if (Object.values(expanded).some(Boolean)) shown.add("column");
    const out: string[] = [];
    for (const kc of catalog.columns) if (shown.has(kc.kind)) for (const p of kc.privileges) if (!out.includes(p)) out.push(p);
    return out;
  }, [catalog.columns, groups, expanded]);

  // ---- Windowing --------------------------------------------------------------------------
  const scroller = useRef<HTMLDivElement>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [height, setHeight] = useState(600);
  useEffect(() => {
    const el = scroller.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setHeight(el.clientHeight));
    ro.observe(el);
    setHeight(el.clientHeight);
    return () => ro.disconnect();
  }, []);
  const first = Math.max(0, Math.floor(scrollTop / ROW_H) - 10);
  const last = Math.min(rows.length, Math.ceil((scrollTop + height) / ROW_H) + 10);

  const click = (cell: CellRef, cur: CellState, option: "perPrivilege" | "column" | "none") => {
    if (!canEdit) return;
    const shown = shownState(pending, pid, cell, cur);
    onPending((p) => setCell(p, principal, cell, cur, nextState(shown, option)));
  };

  const bulk = (row: Extract<MatrixRow, { t: "group" }>, privilege: string, to: CellState) => {
    if (!canEdit) return;
    const cells = row.group.objects
      .filter((o) => o.kind && BULK_KINDS.includes(o.kind) && columnsFor(catalog, o.kind)?.privileges.includes(privilege))
      .map((o) => ({ cell: { object: refOf(o), privilege }, current: currentState(o, pid, privilege) }));
    if (row.group.id === "" && cells.length === 0) {
      // 全局和库: the databases themselves.
      for (const o of row.group.objects) {
        if (o.kind && columnsFor(catalog, o.kind)?.privileges.includes(privilege)) cells.push({ cell: { object: refOf(o), privilege }, current: currentState(o, pid, privilege) });
      }
    }
    onPending((p) => setCells(p, principal, cells, to));
  };

  const width = NAME_W + columns.length * COL_W;

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex shrink-0 flex-wrap items-center gap-1.5 border-b border-border px-3 py-1.5">
        {toolbar}
        <div className="relative w-56">
          <Search className="pointer-events-none absolute top-1.5 left-2 size-3.5 text-faint-foreground" />
          <Input value={search} onChange={(e) => setSearch(e.target.value)} placeholder={tr("users.searchObjects")} className="h-6 pl-7 text-xs" />
        </div>
        <div className="flex flex-wrap items-center gap-1">
          {presentKinds.length > 1 &&
            presentKinds.map((k) => {
              const on = !kinds || kinds.has(k);
              return (
                <button
                  key={k}
                  className={cn("rounded-full border px-2 py-px text-[11px]", on ? "border-primary/50 bg-primary/10 text-foreground" : "border-border text-muted-foreground")}
                  onClick={() =>
                    setKinds((cur) => {
                      const next = new Set(cur ?? presentKinds);
                      if (next.has(k)) next.delete(k);
                      else next.add(k);
                      return next.size === presentKinds.length ? null : next;
                    })
                  }
                >
                  {KIND_LABEL[k]}
                </button>
              );
            })}
        </div>
        <label className="ml-1 flex items-center gap-1 text-[11.5px] text-muted-foreground">
          <input type="checkbox" checked={onlyGranted} onChange={(e) => setOnlyGranted(e.target.checked)} />
          {tr("users.onlyPrivileges")}</label>
        <div className="ml-auto flex items-center gap-2 text-[11px] text-faint-foreground">
          <span className="flex items-center gap-1">
            <CellMark state={1} /> {tr("users.granted")}</span>
          {catalog.columns.some((k) => k.grantOption === "perPrivilege") && (
            <span className="flex items-center gap-1">
              <CellMark state={2} /> {tr("users.grantableGRANTOPTION")}</span>
          )}
          <span className="flex items-center gap-1">
            {trx("users.pending", { swatch: <span className="inline-block size-3 rounded-[3px] bg-primary/25 ring-1 ring-primary" /> })}</span>
        </div>
      </div>
      <div
        ref={scroller}
        className="relative min-h-0 flex-1 overflow-auto"
        onScroll={(e) => setScrollTop(e.currentTarget.scrollTop)}
        role="grid"
        aria-label={tr("users.privilegeMatrix")}
        aria-rowcount={rows.length}
      >
        <div style={{ width, minWidth: "100%" }}>
          <div className="sticky top-0 z-20 flex border-b border-border bg-background" style={{ height: 40 }}>
            <div className="sticky left-0 z-10 flex shrink-0 items-end bg-background px-2 pb-1 text-[11px] text-muted-foreground" style={{ width: NAME_W }}>
              {tr("users.objects", { objectsCount: catalog.objects.length, truncated: catalog.truncated && tr("users.onlyPartlyRead") })}
            </div>
            {columns.map((c) => (
              <div key={c} className="flex shrink-0 items-end justify-center px-0.5 pb-1 text-center overflow-hidden text-[10px] leading-[11px] font-medium break-words text-muted-foreground" style={{ width: COL_W }} title={c}>
                {/* break points after "_" and inside camelCase so AUDIT_ABORT_EXEMPT / readWriteAnyDatabase wrap at word edges */}
                <span className="line-clamp-3">{c.replace(/_/g, "_\u200b").replace(/([a-z])([A-Z])/g, "$1\u200b$2")}</span>
              </div>
            ))}
          </div>
          <div style={{ height: rows.length * ROW_H, position: "relative" }}>
            {rows.slice(first, last).map((r, i) => {
              const idx = first + i;
              return (
                <div key={rowKey(r)} className="absolute left-0 flex" style={{ top: idx * ROW_H, height: ROW_H, width }}>
                  {r.t === "group" ? (
                    <GroupRow
                      row={r}
                      columns={columns}
                      catalog={catalog}
                      pid={pid}
                      pending={pending}
                      canEdit={canEdit}
                      onToggle={() =>
                        setCollapsed((cur) => {
                          const next = new Set(cur);
                          if (next.has(r.group.id)) next.delete(r.group.id);
                          else next.add(r.group.id);
                          return next;
                        })
                      }
                      onBulk={(p, to) => bulk(r, p, to)}
                    />
                  ) : (
                    <ObjectRow
                      row={r}
                      kind={kind}
                      columns={columns}
                      catalog={catalog}
                      pid={pid}
                      pending={pending}
                      canEdit={canEdit}
                      expanded={r.t === "object" && !!expanded[objKey(r.object)]}
                      loading={r.t === "object" && loadingColumns.has(objKey(r.object))}
                      onToggleColumns={onToggleColumns}
                      onClick={click}
                    />
                  )}
                </div>
              );
            })}
          </div>
          {rows.length === 0 && <div className="px-3 py-6 text-center text-[12.5px] text-muted-foreground">{tr("users.noMatchingObjects")}</div>}
        </div>
      </div>
    </div>
  );
}

function rowKey(r: MatrixRow): string {
  if (r.t === "group") return `g:${r.group.id}`;
  if (r.t === "object") return `o:${objKey(r.object)}`;
  return `c:${objKey(r.table)}:${r.column}`;
}

/** The object as a reference (without its ACL). */
function refOf(o: DbObject) {
  return { kind: o.kind, database: o.database, schema: o.schema, name: o.name, detail: o.detail };
}

function CellMark({ state, edited }: { state: CellState; edited?: boolean }) {
  return (
    <span
      className={cn(
        "relative inline-flex size-3.5 items-center justify-center rounded-[3px] border",
        state > 0 ? "border-primary bg-primary text-primary-foreground" : "border-input-border bg-input",
        edited && "ring-2 ring-primary/60 ring-offset-1 ring-offset-background",
      )}
    >
      {state > 0 && <Check className="size-2.5" strokeWidth={3} />}
      {state === 2 && <span className="absolute -top-1.5 -right-2 rounded-[2px] bg-warning px-[2px] text-[8px] leading-[10px] font-bold text-white">G</span>}
    </span>
  );
}

const stateText = (s: number) => [tr("users.notGranted"), tr("users.grantedHeader"), tr("users.grantedGrantable")][s];

interface RowProps {
  columns: string[];
  catalog: ObjectCatalog;
  pid: string;
  pending: Pending;
  canEdit: boolean;
}

const ObjectRow = memo(function ObjectRow({
  row,
  kind,
  columns,
  catalog,
  pid,
  pending,
  canEdit,
  expanded,
  loading,
  onToggleColumns,
  onClick,
}: RowProps & {
  row: Extract<MatrixRow, { t: "object" | "column" }>;
  kind: DbKind;
  expanded: boolean;
  loading: boolean;
  onToggleColumns: (o: DbObject) => void;
  onClick: (cell: CellRef, cur: CellState, option: "perPrivilege" | "column" | "none") => void;
}) {
  const isCol = row.t === "column";
  const obj = isCol ? row.table : row.object;
  const objKind: ObjKind = isCol ? "column" : (obj.kind ?? "global");
  const kc = columnsFor(catalog, objKind);
  const Icon = ICONS[objKind] ?? Table2;
  const ref = isCol ? columnRef(refOf(obj), row.column) : refOf(obj);
  const canColumns = !isCol && (kind === "postgres" || kind === "mysql") && (objKind === "table" || objKind === "view");
  const owner = !isCol && obj.owner === pid;
  const name = isCol ? row.column : objKind === "function" || objKind === "procedure" ? `${obj.name}(${obj.detail ?? ""})` : (obj.name ?? "");
  return (
    <>
      <div
        className={cn("sticky left-0 z-10 flex shrink-0 items-center gap-1 border-b border-border/50 bg-background pr-2 text-[12px]", isCol ? "pl-12" : "pl-5")}
        style={{ width: NAME_W }}
        title={`${KIND_LABEL[objKind]} ${name}${obj.owner ? tr("users.owner", { owner: obj.owner }) : ""}${obj.defaultAcl ? tr("users.noExplicitGrantsShowingDefault") : ""}`}
      >
        {canColumns ? (
          <button className="flex size-4 items-center justify-center text-faint-foreground hover:text-foreground" onClick={() => onToggleColumns(obj)} aria-label={expanded ? tr("users.collapseColumns") : tr("users.expandColumnsColumnPrivileges")} title={expanded ? tr("users.collapseColumns") : tr("users.expandColumnsColumnPrivileges")}>
            {loading ? <Loader2 className="size-3 animate-spin" /> : expanded ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />}
          </button>
        ) : (
          <span className="size-4" />
        )}
        <Icon className="size-3.5 shrink-0 text-muted-foreground" />
        <span className={cn("truncate", isCol && "text-muted-foreground")}>{name}</span>
        {owner && <span className="shrink-0 rounded-[3px] bg-success/15 px-1 text-[10px] text-success">{tr("users.ownerLabel")}</span>}
        {!isCol && (obj.columns?.some((c) => c.acl.some((a) => a.grantee === pid)) ?? false) && !expanded && (
          <span className="shrink-0 rounded-[3px] bg-muted-foreground/12 px-1 text-[10px] text-muted-foreground" title={tr("users.hasColumnPrivilegesExpandSee")}>{tr("design.columns")}</span>
        )}
      </div>
      {columns.map((p) => {
        if (!kc?.privileges.includes(p)) return <div key={p} className="shrink-0 border-b border-border/50 bg-muted/40" style={{ width: COL_W }} />;
        const cur = currentState(obj, pid, p, isCol ? row.column : undefined);
        const cell = { object: ref, privilege: p };
        const shown = shownState(pending, pid, cell, cur);
        const edited = isEdited(pending, pid, cell);
        const pub = !isCol && kind === "postgres" && shown === 0 && publicHas(obj, p);
        return (
          <button
            key={p}
            role="gridcell"
            aria-checked={shown > 0}
            disabled={!canEdit}
            className={cn("flex shrink-0 items-center justify-center border-b border-border/50 hover:bg-hover disabled:cursor-default", edited && "bg-primary/12")}
            style={{ width: COL_W }}
            title={tr("users.on", { privilege: p, name, STATE_TEXT: stateText(shown), pendingWas: edited ? tr("users.pendingWas", { STATE_TEXT: stateText(cur) }) : "", publicNote: pub ? tr("users.publicHasPrivilegeSoEvery") : "" })}
            onClick={() => onClick(cell, cur, kc.grantOption)}
          >
            <CellMark state={shown} edited={edited} />
            {pub && <span className="ml-0.5 text-[9px] text-faint-foreground">P</span>}
          </button>
        );
      })}
    </>
  );
});

const GroupRow = memo(function GroupRow({
  row,
  columns,
  catalog,
  pid,
  pending,
  canEdit,
  onToggle,
  onBulk,
}: RowProps & { row: Extract<MatrixRow, { t: "group" }>; onToggle: () => void; onBulk: (privilege: string, to: CellState) => void }) {
  const objects = row.group.objects;
  const bulkable = objects.filter((o) => o.kind && BULK_KINDS.includes(o.kind));
  const pool = bulkable.length ? bulkable : row.group.id === "" ? objects : [];
  return (
    <>
      <button
        className="sticky left-0 z-10 flex shrink-0 items-center gap-1 border-b border-border bg-muted px-1.5 text-left text-[12px] font-medium hover:bg-active"
        style={{ width: NAME_W }}
        onClick={onToggle}
        aria-expanded={row.open}
      >
        {row.open ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />}
        <span className="truncate">{row.group.label}</span>
        <span className="ml-1 text-[11px] font-normal text-muted-foreground">{objects.length}</span>
      </button>
      {columns.map((p) => {
        const targets = pool.filter((o) => columnsFor(catalog, o.kind ?? "global")?.privileges.includes(p));
        if (!targets.length) return <div key={p} className="shrink-0 border-b border-border bg-muted" style={{ width: COL_W }} />;
        const states = targets.map((o) => shownState(pending, pid, { object: refOf(o), privilege: p }, currentState(o, pid, p)));
        const all = states.every((s) => s > 0);
        const some = !all && states.some((s) => s > 0);
        return (
          <button
            key={p}
            disabled={!canEdit}
            className="flex shrink-0 items-center justify-center border-b border-border bg-muted hover:bg-active disabled:cursor-default"
            style={{ width: COL_W }}
            title={tr("users.allObjectsGroup", { action: all ? tr("users.revoke") : tr("users.grant"), targetsCount: targets.length, privilege: p })}
            onClick={() => onBulk(p, all ? 0 : 1)}
          >
            <span className={cn("inline-flex size-3.5 items-center justify-center rounded-[3px] border border-dashed", all ? "border-primary bg-primary/60 text-primary-foreground" : some ? "border-primary" : "border-input-border")}>
              {all ? <Check className="size-2.5" strokeWidth={3} /> : some ? <span className="h-0.5 w-2 bg-primary" /> : null}
            </span>
          </button>
        );
      })}
    </>
  );
});
