// The table designer tab: columns, indexes, foreign keys, constraints, options and the DDL
// the changes turn into (MySQL, PostgreSQL, SQLite). Edits go to a draft (undo / redo); the
// DDL preview follows the draft; saving prechecks the data and confirms before running.
import {
  AlertTriangle,
  ArrowDown,
  ArrowUp,
  Check as CheckIcon,
  Copy,
  FileCode2,
  KeyRound,
  Loader2,
  Redo2,
  RefreshCw,
  Save,
  Table2,
  Trash2,
  Undo2,
} from "lucide-react";
import { lazy, type ReactNode, Suspense, useEffect, useMemo, useState } from "react";

import { ErrorPanel } from "@/components/tabs/ErrorPanel";
import { Button } from "@/components/ui/button";
import { ProdBadge, TbText, Toolbar } from "@/components/ui/toolbar";
import { type CommandId, registerTabActions, SHORTCUT_LABELS } from "@/lib/commands";
import {
  AUTO_LABEL,
  AUTO_TITLE,
  type Column,
  type DesignDialect,
  type DialectFeatures,
  ddlCount,
  defaultExpressions,
  FK_ACTIONS,
  guessFkColumn,
  features,
  type FkAction,
  type ForeignKey,
  type Index,
  type IndexPart,
  moveColumn,
  movePkColumn,
  newColumn,
  newForeignKey,
  newId,
  newIndex,
  planScript,
  removeColumn,
  type TableDesign,
  togglePrimaryKey,
  typeCategory,
  typeOption,
} from "@/lib/design";
import { cn, formatBytes, formatCount } from "@/lib/utils";
import { keys, onlyCmd } from "@/lib/keys";
import { WINDOWS } from "@/lib/platform";
import { useConnections } from "@/stores/connections";
import {
  copyDdl,
  type DesignState,
  dialectOf,
  discardDesign,
  editDesign,
  isDirty,
  loadDesign,
  loadRefColumns,
  redoDesign,
  reloadDesign,
  saveDesign,
  SECTIONS,
  type Section,
  select,
  setSection,
  setUsing,
  undoDesign,
  useDesign,
  viewDdl,
} from "@/stores/design";
import { blockedWhy, type DesignTab } from "@/stores/tabs";

import { PlanNotes, StatementRow } from "./dialogs";
import { AddButton, cellInput, Check, ColumnPicker, Combo, type ComboOption, Empty, Field, fieldInput, Select } from "./widgets";
import { tr, trx } from "@/i18n";

interface Ctx {
  tab: DesignTab;
  d: DesignState;
  draft: TableDesign;
  dialect: DesignDialect;
  f: DialectFeatures;
  edit: (fn: (t: TableDesign) => TableDesign, key?: string) => void;
}

// The table's 说明 page (1.8.0), beside the structure sections; loaded when first shown.
const TableNotesPanel = lazy(() => import("@/components/notes/TableNotesPanel"));

export default function DesignTabView({ tab, active }: { tab: DesignTab; active: boolean }) {
  const d = useDesign((s) => s.byTab[tab.id]);
  // 说明 shown instead of the sections; stays mounted once shown (an unsaved draft survives).
  const [notes, setNotes] = useState(false);
  const [notesMounted, setNotesMounted] = useState(false);
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const blocked = blockedWhy(tab, useConnections((s) => s.places[tab.connId]));
  const dialect = dialectOf(tab);
  const f = useMemo(() => features(dialect, d?.serverVersion ?? ""), [dialect, d?.serverVersion]);
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    if (!useDesign.getState().byTab[tab.id]) void loadDesign(tab.id);
  }, [tab.id]);

  // Shortcuts of the native menu / App's key handler arrive through the tab's actions.
  useEffect(
    () =>
      registerTabActions(tab.id, {
        design: (id) => designCommand(tab, id),
        refresh: () => void reloadDesign(tab.id),
      }),
    [tab],
  );

  // ⌘1…⌘6 sections; ⌥⌘↑ / ⌥⌘↓ move the selected column.
  useEffect(() => {
    if (!active) return;
    const onKey = (e: KeyboardEvent) => {
      if (document.querySelector('[role="dialog"]')) return;
      const move = WINDOWS ? e.altKey && e.shiftKey && !e.ctrlKey : e.metaKey && e.altKey && !e.ctrlKey && !e.shiftKey;
      if (onlyCmd(e) && /^Digit[1-6]$/.test(e.code)) {
        e.preventDefault();
        setSection(tab.id, SECTIONS[Number(e.code.slice(5)) - 1].id);
      } else if (move && (e.key === "ArrowUp" || e.key === "ArrowDown")) {
        const s = useDesign.getState().byTab[tab.id];
        if (s?.section !== "columns" || !s.selected) return;
        e.preventDefault();
        moveSelected(tab, e.key === "ArrowUp" ? -1 : 1);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [active, tab]);

  if (!d || (d.loading && !d.draft)) {
    return (
      <div className="flex h-full items-center justify-center gap-2 text-[13px] text-muted-foreground">
        <Loader2 className="size-4 animate-spin" />
        {tr("design.readingTableStructure")}</div>
    );
  }
  if (d.loadError && !d.draft) {
    return (
      <div className="flex h-full flex-col">
        <ErrorPanel error={d.loadError} />
        <div className="p-3">
          <Button variant="secondary" size="sm" onClick={() => void loadDesign(tab.id)}>
            <RefreshCw />
            {tr("common.retry")}</Button>
        </div>
      </div>
    );
  }
  const draft = d.draft!;
  const ctx: Ctx = { tab, d, draft, dialect, f, edit: (fn, key) => editDesign(tab.id, fn, key) };
  const prod = cfg?.environment === "prod";
  const dirty = isDirty(tab.id);
  const plan = d.plan;
  const ddl = ddlCount(plan);
  const where = [tab.table.database, tab.table.schema].filter(Boolean).join(" · ");
  const busy = d.saving || d.loading;

  return (
    <div className="flex h-full min-h-0 flex-col">
      {/* Header: name, where, size; DDL; undo / redo / reload; save. */}
      <Toolbar prod={prod} className="h-10 px-2">
        <Table2 className="ml-1 size-3.5 shrink-0 text-muted-foreground" />
        <input
          value={draft.name}
          placeholder={tr("transfer.tableName")}
          spellCheck={false}
          autoFocus={tab.isNew}
          onChange={(e) => {
            const name = e.target.value;
            ctx.edit((t) => ({ ...t, name }), "table-name");
          }}
          title={tab.isNew ? tr("design.nameNewTable") : tr("design.renamedRENAMERunsWhenSaving")}
          className="h-7 w-[220px] shrink-0 group-data-[tb3]/tb:w-40 rounded-md border border-transparent bg-transparent px-1.5 text-[13.5px] font-semibold outline-none hover:border-border focus:border-primary/60 focus:bg-input"
        />
        <span className="truncate text-[12px] text-muted-foreground">{where}</span>
        {d.stats && (
          <span className="shrink-0 text-[12px] whitespace-nowrap text-faint-foreground tabular-nums group-data-[tb2]/tb:hidden" title={d.stats.exact ? tr("explain.rowsHeader") : tr("design.estimatedRowCountStatistics")}>
            {d.stats.rows !== null ? tr("design.rows", { approx: d.stats.exact ? "" : "≈", rows: formatCount(d.stats.rows) }) : ""}
            {d.stats.bytes !== null ? ` · ${formatBytes(d.stats.bytes)}` : ""}
          </span>
        )}
        {tab.isNew && <span className="shrink-0 rounded bg-success/15 px-1.5 py-px text-[10.5px] font-medium text-success">{tr("design.newTable")}</span>}
        <div className="ml-auto flex shrink-0 items-center gap-1">
          {prod && <ProdBadge className="mr-1" />}
          <Button variant="ghost" size="sm" onClick={() => void viewDdl(tab.id)} title={tr("design.tablesCurrentFullDDL")}>
            <FileCode2 />
            <TbText>{tr("design.viewDDL")}</TbText>
          </Button>
          <Button
            variant="ghost"
            size="icon-sm"
            title={tr("design.copyDDL")}
            onClick={() =>
              void copyDdl(tab.id).then((ok) => {
                if (!ok) return;
                setCopied(true);
                window.setTimeout(() => setCopied(false), 1500);
              })
            }
          >
            {copied ? <CheckIcon className="text-success" /> : <Copy />}
          </Button>
          <div className="mx-0.5 h-4 w-px bg-border" />
          <Button variant="ghost" size="icon-sm" blocked={blocked} disabled={busy || d.undo.length === 0} onClick={() => undoDesign(tab.id)} title={tr("design.undo", { undo_edit: SHORTCUT_LABELS.undo_edit })}>
            <Undo2 />
          </Button>
          <Button variant="ghost" size="icon-sm" blocked={blocked} disabled={busy || d.redo.length === 0} onClick={() => redoDesign(tab.id)} title={tr("tabs.redo", { redo_edit: SHORTCUT_LABELS.redo_edit })}>
            <Redo2 />
          </Button>
          {!tab.isNew && (
            <Button variant="ghost" size="icon-sm" disabled={busy} onClick={() => void reloadDesign(tab.id)} title={tr("design.reload", { refresh: SHORTCUT_LABELS.refresh })}>
              {d.loading ? <Loader2 className="animate-spin" /> : <RefreshCw />}
            </Button>
          )}
          <div className="mx-0.5 h-4 w-px bg-border" />
          <span
            className={cn(
              "px-1 text-xs whitespace-nowrap tabular-nums",
              plan?.errors.length
                ? "text-destructive"
                : dirty
                  ? "font-medium text-warning"
                  : "text-faint-foreground group-data-[tb2]/tb:hidden",
            )}
          >
            {plan?.errors.length ? tr("design.problems", { errorsCount: plan.errors.length }) : dirty ? (ddl ? tr("design.ddlStatements", { ddl }) : tr("design.changed")) : tr("tabs.noChanges")}
          </span>
          <Button
            size="sm"
            variant={plan?.dangerous ? "destructive" : "default"}
            blocked={blocked}
            disabled={busy || !dirty}
            onClick={() => void saveDesign(tab.id)}
            title={`${tab.isNew ? tr("design.createTable") : tr("design.saveTableStructure")} (${SHORTCUT_LABELS.save_edits})`}
          >
            {d.saving ? <Loader2 className="animate-spin" /> : <Save />}
            <TbText step={3}>{tab.isNew ? tr("design.create") : tr("tabs.save")}</TbText>
          </Button>
        </div>
      </Toolbar>

      {/* Sections. */}
      <div className="flex h-8 shrink-0 items-end gap-0.5 border-b border-border px-2">
        {SECTIONS.map((s, i) => {
          const n = sectionCount(s.id, draft, dialect);
          return (
            <button
              key={s.id}
              type="button"
              title={keys(`⌘${i + 1}`)}
              onClick={() => {
                setNotes(false);
                setSection(tab.id, s.id);
              }}
              className={cn(
                "-mb-px flex h-7 items-center gap-1.5 rounded-t-md border border-transparent px-2.5 text-[12.5px] text-muted-foreground hover:text-foreground",
                !notes && d.section === s.id && "border-border border-b-background bg-background font-medium text-foreground",
              )}
            >
              {s.label}
              {n !== null && <span className="text-[11px] text-faint-foreground tabular-nums">{n}</span>}
              {s.id === "ddl" && plan?.dangerous && <AlertTriangle className="size-3 text-destructive" />}
              {s.id === "ddl" && !!plan?.errors.length && <span className="size-1.5 rounded-full bg-destructive" />}
            </button>
          );
        })}
        {!tab.isNew && (
          <button
            type="button"
            title={tr("design.tableNotesWhatColumnsValues")}
            onClick={() => {
              setNotes(true);
              setNotesMounted(true);
            }}
            className={cn(
              "-mb-px ml-2 flex h-7 items-center gap-1.5 rounded-t-md border border-transparent px-2.5 text-[12.5px] text-muted-foreground hover:text-foreground",
              notes && "border-border border-b-background bg-background font-medium text-foreground",
            )}
          >
            {tr("palette.notes")}</button>
        )}
      </div>

      {notesMounted && (
        <Suspense fallback={null}>
          <TableNotesPanel
            className={cn("min-h-0 flex-1", !notes && "hidden")}
            connId={tab.connId}
            database={tab.table.database}
            schema={tab.table.schema ?? null}
            name={tab.table.name}
            kind="table"
            columns={draft.columns.map((c) => ({ name: c.name, type: c.dataType }))}
          />
        </Suspense>
      )}

      {!notes && d.notes.length > 0 && d.section !== "ddl" && (
        <div className="border-b border-border bg-muted px-3 py-1 text-[11.5px] text-muted-foreground">{d.notes.join(tr("common.semiSep"))}</div>
      )}

      <div className={cn("min-h-0 flex-1", notes && "hidden")}>
        {d.section === "columns" && <ColumnsSection ctx={ctx} />}
        {d.section === "indexes" && <IndexesSection ctx={ctx} />}
        {d.section === "foreignKeys" && <ForeignKeysSection ctx={ctx} />}
        {d.section === "constraints" && <ConstraintsSection ctx={ctx} />}
        {d.section === "options" && <OptionsSection ctx={ctx} />}
        {d.section === "ddl" && <DdlSection ctx={ctx} />}
      </div>
    </div>
  );
}

function sectionCount(s: Section, t: TableDesign, dialect: DesignDialect): number | null {
  switch (s) {
    case "columns":
      return t.columns.length;
    case "indexes":
      return t.indexes.length;
    case "foreignKeys":
      return t.foreignKeys.length;
    case "constraints":
      return t.checks.length + (dialect === "mysql" ? 0 : t.uniques.length);
    default:
      return null;
  }
}

// ---- Commands ---------------------------------------------------------------------------------

/** ⌘S, ⌥⌘P, ⌘R, ⌘Z, ⇧⌘Z, ⌘I, ⌘D, ⌘⌫ and 放弃全部改动 in a designer. */
function designCommand(tab: DesignTab, id: CommandId) {
  const d = useDesign.getState().byTab[tab.id];
  if (!d?.draft) return;
  switch (id) {
    case "save_edits":
      void saveDesign(tab.id);
      break;
    case "preview_edits":
      setSection(tab.id, "ddl");
      break;
    case "undo_edit":
      undoDesign(tab.id);
      break;
    case "redo_edit":
      redoDesign(tab.id);
      break;
    case "add_row":
      addItem(tab, d);
      break;
    case "duplicate_row":
      if (d.section === "columns" && d.selected) {
        const c = d.draft.columns.find((x) => x.id === d.selected);
        if (!c) break;
        const copy: Column = { ...c, id: newId(), name: `${c.name}_copy`, auto: null, sequence: null };
        editDesign(tab.id, (t) => {
          const i = t.columns.findIndex((x) => x.id === c.id);
          const columns = [...t.columns];
          columns.splice(i + 1, 0, copy);
          return { ...t, columns };
        });
        select(tab.id, copy.id);
      }
      break;
    case "delete_rows": {
      // From the native menu while typing: the field's own ⌘⌫, not the selected row.
      const el = document.activeElement;
      if (el instanceof HTMLElement && el.closest("input, textarea, select")) break;
      deleteSelected(tab, d);
      break;
    }
    case "refresh":
      if (!tab.isNew) void reloadDesign(tab.id);
      break;
    case "discard_edits":
      discardDesign(tab.id);
      break;
  }
}

function addItem(tab: DesignTab, d: DesignState) {
  const draft = d.draft!;
  const dialect = dialectOf(tab);
  switch (d.section) {
    case "columns": {
      const c = newColumn(dialect, draft);
      editDesign(tab.id, (t) => {
        // After the selected column (MySQL / SQLite place it there), else at the end.
        const at = d.selected ? t.columns.findIndex((x) => x.id === d.selected) : -1;
        const columns = [...t.columns];
        if (at >= 0 && dialect !== "postgres") columns.splice(at + 1, 0, c);
        else columns.push(c);
        return { ...t, columns };
      });
      select(tab.id, c.id);
      requestAnimationFrame(() => document.querySelector<HTMLInputElement>(`[data-col-name="${c.id}"]`)?.select());
      break;
    }
    case "indexes": {
      const ix = newIndex(draft, d.selected && draft.columns.some((c) => c.id === d.selected) ? d.selected : undefined);
      editDesign(tab.id, (t) => ({ ...t, indexes: [...t.indexes, ix] }));
      select(tab.id, ix.id);
      break;
    }
    case "foreignKeys": {
      const fk = newForeignKey(draft);
      editDesign(tab.id, (t) => ({ ...t, foreignKeys: [...t.foreignKeys, fk] }));
      select(tab.id, fk.id);
      break;
    }
    case "constraints": {
      const id = newId();
      editDesign(tab.id, (t) => ({ ...t, checks: [...t.checks, { id, name: `${t.name || "t"}_check${t.checks.length + 1}`, expression: "" }] }));
      select(tab.id, id);
      break;
    }
  }
}

function deleteSelected(tab: DesignTab, d: DesignState) {
  const id = d.selected;
  if (!id) return;
  editDesign(tab.id, (t) => {
    switch (d.section) {
      case "columns":
        return removeColumn(t, id);
      case "indexes":
        return { ...t, indexes: t.indexes.filter((x) => x.id !== id) };
      case "foreignKeys":
        return { ...t, foreignKeys: t.foreignKeys.filter((x) => x.id !== id) };
      case "constraints":
        return { ...t, checks: t.checks.filter((x) => x.id !== id), uniques: t.uniques.filter((x) => x.id !== id) };
      default:
        return t;
    }
  });
  select(tab.id, null);
}

/** Whether column `id` may move by `delta` (PostgreSQL: only new columns among new ones). */
function canMove(tab: DesignTab, d: DesignState, id: string, delta: number): boolean {
  const cols = d.draft?.columns ?? [];
  const i = cols.findIndex((c) => c.id === id);
  const j = i + delta;
  if (i < 0 || j < 0 || j >= cols.length) return false;
  if (dialectOf(tab) !== "postgres") return true;
  const existing = (cid: string) => !!d.original?.columns.some((c) => c.id === cid);
  return !existing(cols[i].id) && !existing(cols[j].id);
}

function moveSelected(tab: DesignTab, delta: number) {
  const d = useDesign.getState().byTab[tab.id];
  if (!d?.selected || !canMove(tab, d, d.selected, delta)) return;
  editDesign(tab.id, (t) => moveColumn(t, d.selected!, delta));
}

// ---- Layout -------------------------------------------------------------------------------------

/** A list on top, the selected item's details under it. */
function Split({ list, detail, toolbar }: { list: ReactNode; detail: ReactNode; toolbar: ReactNode }) {
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex h-8 shrink-0 items-center gap-1 border-b border-border px-2">{toolbar}</div>
      <div className="min-h-0 flex-1 overflow-auto">{list}</div>
      {detail && <div className="max-h-[46%] shrink-0 overflow-auto border-t border-border bg-muted/40 px-4 py-3">{detail}</div>}
    </div>
  );
}

function Th({ children, className, title }: { children?: ReactNode; className?: string; title?: string }) {
  return (
    <th title={title} className={cn("sticky top-0 z-10 border-b border-border bg-background px-1.5 py-1 text-left text-[11.5px] font-medium whitespace-nowrap text-muted-foreground", className)}>
      {children}
    </th>
  );
}

function Row({ selected, onSelect, children, isNew }: { selected: boolean; onSelect: () => void; children: ReactNode; isNew?: boolean }) {
  return (
    <tr
      onPointerDown={onSelect}
      className={cn("h-[28px] border-b border-border/60", selected ? "bg-selection" : "hover:bg-hover/60", isNew && !selected && "bg-success/[0.04]")}
    >
      {children}
    </tr>
  );
}

function RemoveButton({ onClick, title = tr("users.deleteVerb") }: { onClick: () => void; title?: string }) {
  return (
    <button type="button" title={title} onClick={onClick} className="rounded p-1 text-faint-foreground hover:bg-hover hover:text-destructive">
      <Trash2 className="size-3.5" />
    </button>
  );
}

// ---- Columns --------------------------------------------------------------------------------------

/** Length and scale are plain numbers; drop anything else as it is typed. */
function digits(v: string): string | null {
  return v.replace(/\D/g, "") || null;
}

function updateColumn(ctx: Ctx, id: string, p: Partial<Column>, key?: string) {
  ctx.edit((t) => ({ ...t, columns: t.columns.map((c) => (c.id === id ? { ...c, ...p } : c)) }), key ? `${id}:${key}` : undefined);
}

function ColumnsSection({ ctx }: { ctx: Ctx }) {
  const { tab, d, draft, dialect, f } = ctx;
  const types = d.catalog?.types ?? [];
  const typeOptions: ComboOption[] = types.map((t) => ({ value: t.name, hint: t.values?.length ? tr("design.enum") : categoryLabel(t.category) }));
  const pk = draft.primaryKey?.columns ?? [];
  const selected = draft.columns.find((c) => c.id === d.selected) ?? null;
  const pgReorderNote = dialect === "postgres" ? tr("design.postgreSQLCantReorderExistingColumns") : undefined;
  return (
    <Split
      toolbar={
        <>
          <AddButton label={tr("design.addColumn")} shortcut={SHORTCUT_LABELS.add_row} onClick={() => addItem(tab, d)} />
          <Button
            variant="ghost"
            size="icon-sm"
            disabled={!selected || !canMove(tab, d, selected.id, -1)}
            title={pgReorderNote && selected && d.original?.columns.some((c) => c.id === selected.id) ? pgReorderNote : tr("design.moveUp")}
            onClick={() => moveSelected(tab, -1)}
          >
            <ArrowUp />
          </Button>
          <Button
            variant="ghost"
            size="icon-sm"
            disabled={!selected || !canMove(tab, d, selected.id, 1)}
            title={pgReorderNote && selected && d.original?.columns.some((c) => c.id === selected.id) ? pgReorderNote : tr("design.moveDown")}
            onClick={() => moveSelected(tab, 1)}
          >
            <ArrowDown />
          </Button>
          <Button variant="ghost" size="icon-sm" disabled={!selected} title={tr("design.deleteColumn", { delete_rows: SHORTCUT_LABELS.delete_rows })} onClick={() => deleteSelected(tab, d)}>
            <Trash2 />
          </Button>
          {dialect === "postgres" && (
            <span className="ml-2 text-[11px] text-faint-foreground">{tr("design.postgreSQLDoesntSupportReorderingExi")}</span>
          )}
          {dialect === "sqlite" && <span className="ml-2 text-[11px] text-faint-foreground">{tr("design.sQLiteChangingTypeConstraintColumn")}</span>}
        </>
      }
      list={
        <table className="w-full border-collapse">
          <thead>
            <tr>
              <Th className="w-7 text-center">#</Th>
              <Th className="w-[15%]">{tr("common.name")}</Th>
              <Th className="w-[14%]">{tr("common.type")}</Th>
              <Th className="w-[64px]">{tr("design.length")}</Th>
              <Th className="w-[52px]">{tr("design.scale")}</Th>
              <Th className="w-[54px] text-center" title={tr("design.nullNotAllowed")}>{tr("design.notNull")}</Th>
              <Th className="w-[54px] text-center" title={tr("design.primaryKeyNumberOrderComposite")}>{tr("design.pk")}</Th>
              <Th className="w-[19%]">{tr("design.default")}</Th>
              <Th className="w-[128px]">{tr("design.autoInc")}</Th>
              <Th>{tr("design.comment")}</Th>
              <Th className="w-8" />
            </tr>
          </thead>
          <tbody>
            {draft.columns.map((c, i) => {
              const opt = typeOption(types, c.dataType);
              const cat = typeCategory(dialect, types, c.dataType);
              const inPk = pk.indexOf(c.id);
              const isNew = !d.original?.columns.some((o) => o.id === c.id);
              return (
                <Row key={c.id} selected={d.selected === c.id} onSelect={() => select(tab.id, c.id)} isNew={isNew}>
                  <td className="text-center text-[11px] text-faint-foreground tabular-nums">{i + 1}</td>
                  <td className="px-0.5">
                    <input
                      data-col-name={c.id}
                      value={c.name}
                      spellCheck={false}
                      placeholder={tr("design.columnName")}
                      className={cn(cellInput, "font-medium")}
                      onChange={(e) => updateColumn(ctx, c.id, { name: e.target.value }, "name")}
                    />
                  </td>
                  <td className="px-0.5">
                    <Combo
                      value={c.dataType}
                      options={typeOptions}
                      onChange={(v) => {
                        const o = typeOption(types, v);
                        const p: Partial<Column> = { dataType: v };
                        if (o) {
                          p.length = o.length ? (c.length && opt?.length ? c.length : o.defaultLength) : null;
                          if (!o.scale) p.scale = null;
                          if (o.category === "enum" && o.values?.length) p.values = [];
                        }
                        updateColumn(ctx, c.id, p, "type");
                      }}
                      placeholder={tr("common.type")}
                      mono
                    />
                  </td>
                  <td className="px-0.5">
                    <input
                      value={c.length ?? ""}
                      disabled={opt ? !opt.length : false}
                      className={cn(cellInput, "font-mono text-[12px] tabular-nums")}
                      inputMode="numeric"
                      onChange={(e) => updateColumn(ctx, c.id, { length: digits(e.target.value) }, "length")}
                      placeholder={opt?.length ? (opt.defaultLength ?? "") : ""}
                    />
                  </td>
                  <td className="px-0.5">
                    <input
                      value={c.scale ?? ""}
                      disabled={opt ? !opt.scale : false}
                      className={cn(cellInput, "font-mono text-[12px] tabular-nums")}
                      inputMode="numeric"
                      onChange={(e) => updateColumn(ctx, c.id, { scale: digits(e.target.value) }, "scale")}
                    />
                  </td>
                  <td className="text-center">
                    <input
                      type="checkbox"
                      className="size-3.5 accent-primary"
                      checked={!c.nullable || inPk >= 0}
                      disabled={inPk >= 0}
                      title={inPk >= 0 ? tr("design.primaryKeyColumnsNeverAllow") : tr("design.nullNotAllowed")}
                      onChange={(e) => updateColumn(ctx, c.id, { nullable: !e.target.checked })}
                    />
                  </td>
                  <td className="text-center">
                    <button
                      type="button"
                      onClick={() => ctx.edit((t) => togglePrimaryKey(t, c.id))}
                      className={cn("inline-flex h-5 min-w-5 items-center justify-center gap-0.5 rounded px-1 text-[11px]", inPk >= 0 ? "text-warning" : "text-faint-foreground/50 hover:text-muted-foreground")}
                      title={inPk >= 0 ? tr("design.removePrimaryKey") : tr("design.addPrimaryKey")}
                    >
                      <KeyRound className="size-3.5" />
                      {inPk >= 0 && pk.length > 1 && <span className="tabular-nums">{inPk + 1}</span>}
                    </button>
                  </td>
                  <td className="px-0.5">
                    <DefaultCell ctx={ctx} c={c} category={cat} />
                  </td>
                  <td className="px-0.5">
                    <Select
                      className="w-full"
                      value={c.auto ?? ""}
                      title={c.auto ? AUTO_TITLE[c.auto] : undefined}
                      disabled={!!c.generated}
                      onChange={(v) => updateColumn(ctx, c.id, { auto: (v || null) as Column["auto"], ...(v ? { default: null, nullable: false } : {}) })}
                      options={[{ value: "", label: "—" }, ...f.autoKinds.map((k) => ({ value: k, label: AUTO_LABEL[k] }))]}
                    />
                  </td>
                  <td className="px-0.5">
                    <input
                      value={c.comment ?? ""}
                      disabled={!f.columnComments}
                      placeholder={f.columnComments ? "" : tr("design.sQLiteHasNoComments")}
                      className={cellInput}
                      onChange={(e) => updateColumn(ctx, c.id, { comment: e.target.value || null }, "comment")}
                    />
                  </td>
                  <td>
                    <RemoveButton title={tr("design.deleteColumnTooltip")} onClick={() => ctx.edit((t) => removeColumn(t, c.id))} />
                  </td>
                </Row>
              );
            })}
          </tbody>
        </table>
      }
      detail={selected && <ColumnDetail ctx={ctx} c={selected} />}
    />
  );
}

function categoryLabel(c: string): string {
  return (
    { string: tr("library.textKind"), integer: tr("transfer.integer"), decimal: tr("design.decimal"), float: tr("design.float"), bool: tr("library.boolean"), datetime: tr("design.dateTime"), binary: tr("design.binary"), json: "JSON", enum: tr("design.enum") }[c] ?? ""
  );
}

/** Default: none / a value (quoted when written) / an expression (written as is). */
function DefaultCell({ ctx, c, category }: { ctx: Ctx; c: Column; category: string }) {
  const mode = c.generated || c.auto ? "off" : (c.default?.kind ?? "none");
  const exprs = defaultExpressions(ctx.dialect, category).map((v) => ({ value: v }));
  if (mode === "off") return <span className="px-1.5 text-[11.5px] text-faint-foreground">{c.generated ? tr("design.generated") : tr("tabs.auto")}</span>;
  return (
    <div className="flex min-w-0 items-center gap-0.5">
      <Select
        className="w-[52px] shrink-0 text-[11.5px] text-muted-foreground"
        value={mode}
        title={tr("design.noDefaultValueWrittenLiteral")}
        onChange={(v) =>
          updateColumn(ctx, c.id, {
            default: v === "none" ? null : { kind: v as "value" | "expression", text: c.default?.text ?? (v === "expression" ? (exprs[0]?.value ?? "") : "") },
          })
        }
        options={[
          { value: "none", label: tr("common.none") },
          { value: "value", label: tr("design.value") },
          { value: "expression", label: tr("design.expression") },
        ]}
      />
      {mode === "value" && (
        <input
          value={c.default?.text ?? ""}
          spellCheck={false}
          placeholder={tr("design.emptyString")}
          className={cn(cellInput, "font-mono text-[12px]")}
          onChange={(e) => updateColumn(ctx, c.id, { default: { kind: "value", text: e.target.value } }, "default")}
        />
      )}
      {mode === "expression" && (
        <Combo
          value={c.default?.text ?? ""}
          options={exprs}
          mono
          className="flex-1"
          onChange={(v) => updateColumn(ctx, c.id, { default: { kind: "expression", text: v } }, "default")}
        />
      )}
    </div>
  );
}

function ColumnDetail({ ctx, c }: { ctx: Ctx; c: Column }) {
  const { d, dialect, f, draft } = ctx;
  const types = d.catalog?.types ?? [];
  const cat = typeCategory(dialect, types, c.dataType);
  const pgEnum = dialect === "postgres" ? typeOption(types, c.dataType)?.values : undefined;
  const collations = (d.catalog?.collations ?? [])
    .filter(([, cs]) => !c.charset || !cs || cs === c.charset)
    .map(([name, cs]) => ({ value: name, hint: cs || undefined }));
  const charsets = (d.catalog?.charsets ?? []).map((v) => ({ value: v }));
  const pk = draft.primaryKey?.columns ?? [];
  const inPk = pk.indexOf(c.id);
  const textual = cat === "string" || cat === "enum";
  return (
    <div className="grid max-w-[920px] grid-cols-4 gap-x-4 gap-y-2.5">
      <div className="col-span-4 flex items-center gap-2 text-[12.5px]">
        <span className="font-medium">{c.name || tr("design.unnamed")}</span>
        <span className="font-mono text-[11.5px] text-muted-foreground">{c.dataType}</span>
        {inPk >= 0 && pk.length > 1 && (
          <span className="ml-2 flex items-center gap-1 text-[11.5px] text-muted-foreground">
            {tr("design.primaryKeyColumn", { position: inPk + 1 })}<Button variant="ghost" size="icon-sm" disabled={inPk === 0} onClick={() => ctx.edit((t) => movePkColumn(t, c.id, -1))} title={tr("design.moveEarlierPrimaryKey")}>
              <ArrowUp />
            </Button>
            <Button variant="ghost" size="icon-sm" disabled={inPk === pk.length - 1} onClick={() => ctx.edit((t) => movePkColumn(t, c.id, 1))} title={tr("design.moveLaterPrimaryKey")}>
              <ArrowDown />
            </Button>
          </span>
        )}
      </div>
      {f.unsigned && (cat === "integer" || cat === "decimal" || cat === "float") && (
        <Field label={tr("design.numeric")}>
          <Check checked={!!c.unsigned} onChange={(v) => updateColumn(ctx, c.id, { unsigned: v })} label={tr("design.unsigned")} />
        </Field>
      )}
      {f.arrays && (
        <Field label={tr("design.array")}>
          <Check checked={!!c.array} onChange={(v) => updateColumn(ctx, c.id, { array: v })} label={`${c.dataType || tr("common.type")}[]`} />
        </Field>
      )}
      {f.charset && textual && (
        <Field label={tr("design.characterSet")}>
          <Combo value={c.charset ?? ""} options={charsets} inputClassName={fieldInput} placeholder={tr("design.sameTable")} onChange={(v) => updateColumn(ctx, c.id, { charset: v || null }, "charset")} />
        </Field>
      )}
      {(textual || dialect !== "mysql") && (
        <Field label={tr("design.collation")}>
          <Combo
            value={c.collation ?? ""}
            options={collations}
            inputClassName={fieldInput}
            placeholder={dialect === "mysql" ? tr("design.sameTable") : tr("grid.default")}
            onChange={(v) => updateColumn(ctx, c.id, { collation: v || null }, "collation")}
          />
        </Field>
      )}
      {f.onUpdate && cat === "datetime" && (
        <Field label={tr("design.update")}>
          <Check
            checked={!!c.onUpdate}
            onChange={(v) => updateColumn(ctx, c.id, { onUpdate: v ? (c.length ? `CURRENT_TIMESTAMP(${c.length})` : "CURRENT_TIMESTAMP") : null })}
            label="ON UPDATE CURRENT_TIMESTAMP"
          />
        </Field>
      )}
      {f.enumValues && cat === "enum" && <EnumValues ctx={ctx} c={c} />}
      {pgEnum && (
        <Field label={tr("design.enumTypeValues")} wide>
          <span className="font-mono text-[11.5px] text-muted-foreground">{pgEnum.map((v) => `'${v}'`).join(", ")}</span>
        </Field>
      )}
      <Field label={tr("design.generatedColumn")} wide hint={c.generated ? (f.virtualGenerated ? tr("design.storedKeptTableVIRTUALComputed") : tr("design.postgreSQLGeneratedColumnsAlwaysSTOR")) : undefined}>
        <div className="flex items-center gap-2">
          <Check
            checked={!!c.generated}
            onChange={(v) => updateColumn(ctx, c.id, { generated: v ? { expression: "", stored: true } : null, ...(v ? { default: null, auto: null } : {}) })}
            label={tr("design.computedExpression")}
          />
          {c.generated && (
            <>
              <input
                value={c.generated.expression}
                spellCheck={false}
                placeholder="price * qty"
                className={cn(fieldInput, "flex-1 font-mono text-[12px]")}
                onChange={(e) => updateColumn(ctx, c.id, { generated: { ...c.generated!, expression: e.target.value } }, "generated")}
              />
              <Select
                className="h-7 border-input-border bg-input"
                value={c.generated.stored ? "stored" : "virtual"}
                disabled={!f.virtualGenerated}
                onChange={(v) => updateColumn(ctx, c.id, { generated: { ...c.generated!, stored: v === "stored" } })}
                options={[
                  { value: "stored", label: "STORED" },
                  { value: "virtual", label: "VIRTUAL" },
                ]}
              />
            </>
          )}
        </div>
      </Field>
      {dialect === "postgres" && c.auto === "serial" && c.sequence && (
        <Field label={tr("users.sequence")}>
          <span className="font-mono text-[11.5px] text-muted-foreground">{c.sequence}</span>
        </Field>
      )}
    </div>
  );
}

/** MySQL ENUM / SET members, in order. */
function EnumValues({ ctx, c }: { ctx: Ctx; c: Column }) {
  const values = c.values ?? [];
  const [text, setText] = useState("");
  const set = (v: string[]) => updateColumn(ctx, c.id, { values: v });
  return (
    <Field label={tr("design.values", { dataType: c.dataType.toUpperCase() })} wide hint={tr("design.removingValueThatsUseBreaks")}>
      <div className="flex flex-wrap items-center gap-1">
        {values.map((v, i) => (
          <span key={`${i}:${v}`} className="inline-flex h-[22px] items-center gap-0.5 rounded-[4px] bg-background pr-0.5 pl-1.5 font-mono text-[11.5px] ring-1 ring-border">
            {v === "" ? <span className="text-faint-foreground">''</span> : v}
            <button type="button" disabled={i === 0} className="p-px text-faint-foreground hover:text-foreground disabled:opacity-30" onClick={() => set(swap(values, i, i - 1))} title={tr("design.moveEarlier")}>
              <ArrowUp className="size-3" />
            </button>
            <button type="button" className="p-px text-faint-foreground hover:text-destructive" onClick={() => set(values.filter((_, j) => j !== i))} title={tr("users.remove")}>
              ×
            </button>
          </span>
        ))}
        <form
          onSubmit={(e) => {
            e.preventDefault();
            if (values.includes(text)) return;
            set([...values, text]);
            setText("");
          }}
        >
          <input value={text} onChange={(e) => setText(e.target.value)} placeholder={tr("design.newValuePressReturnAdd")} className={cn(fieldInput, "h-[22px] w-[150px] font-mono text-[11.5px]")} />
        </form>
      </div>
    </Field>
  );
}

function swap<T>(a: T[], i: number, j: number): T[] {
  if (j < 0 || j >= a.length) return a;
  const b = [...a];
  [b[i], b[j]] = [b[j], b[i]];
  return b;
}

// ---- Indexes --------------------------------------------------------------------------------------

function partsText(t: TableDesign, ix: Index): string {
  return ix.parts
    .map((p) => {
      const base = p.column ? t.columns.find((c) => c.id === p.column)?.name || "?" : `(${p.expression ?? ""})`;
      return `${base}${p.prefix ? `(${p.prefix})` : ""}${p.descending ? " DESC" : ""}`;
    })
    .join(", ");
}

function updateIndex(ctx: Ctx, id: string, p: Partial<Index>, key?: string) {
  ctx.edit((t) => ({ ...t, indexes: t.indexes.map((x) => (x.id === id ? { ...x, ...p } : x)) }), key ? `${id}:${key}` : undefined);
}

function IndexesSection({ ctx }: { ctx: Ctx }) {
  const { tab, d, draft, dialect, f } = ctx;
  const selected = draft.indexes.find((x) => x.id === d.selected) ?? null;
  return (
    <Split
      toolbar={
        <>
          <AddButton label={tr("design.addIndex")} shortcut={SHORTCUT_LABELS.add_row} onClick={() => addItem(tab, d)} />
          <Button variant="ghost" size="icon-sm" disabled={!selected} title={tr("design.deleteIndex", { delete_rows: SHORTCUT_LABELS.delete_rows })} onClick={() => deleteSelected(tab, d)}>
            <Trash2 />
          </Button>
          {dialect !== "mysql" && <span className="ml-2 text-[11px] text-faint-foreground">{tr("design.indexesComePrimaryKeyUnique")}</span>}
        </>
      }
      list={
        draft.indexes.length === 0 ? (
          <Empty>{tr("design.noIndexesYetPressI")}</Empty>
        ) : (
          <table className="w-full border-collapse">
            <thead>
              <tr>
                <Th className="w-[26%]">{tr("common.name")}</Th>
                <Th>{tr("design.columns")}</Th>
                <Th className="w-[60px] text-center">{tr("design.unique")}</Th>
                <Th className="w-[130px]">{dialect === "mysql" ? tr("common.type") : dialect === "postgres" ? tr("design.method") : ""}</Th>
                {f.partialIndex && <Th className="w-[20%]">{tr("design.conditionWHERE")}</Th>}
                <Th className="w-8" />
              </tr>
            </thead>
            <tbody>
              {draft.indexes.map((ix) => (
                <Row key={ix.id} selected={d.selected === ix.id} onSelect={() => select(tab.id, ix.id)} isNew={!d.original?.indexes.some((o) => o.id === ix.id)}>
                  <td className="px-0.5">
                    <input value={ix.name} spellCheck={false} className={cn(cellInput, "font-medium")} onChange={(e) => updateIndex(ctx, ix.id, { name: e.target.value }, "name")} />
                  </td>
                  <td className="truncate px-1.5 font-mono text-[12px]">
                    {ix.parts.length ? partsText(draft, ix) : <span className="font-sans text-destructive">{tr("design.chooseColumns")}</span>}
                    {!!ix.include?.length && (
                      <span className="text-muted-foreground"> INCLUDE ({ix.include.map((id) => draft.columns.find((c) => c.id === id)?.name).join(", ")})</span>
                    )}
                  </td>
                  <td className="text-center">
                    <input
                      type="checkbox"
                      className="size-3.5 accent-primary"
                      checked={!!ix.unique}
                      disabled={ix.kind === "fulltext" || ix.kind === "spatial"}
                      onChange={(e) => updateIndex(ctx, ix.id, { unique: e.target.checked })}
                    />
                  </td>
                  <td className="px-0.5">
                    {dialect === "mysql" && (
                      <Select
                        className="w-full"
                        value={ix.kind ?? "normal"}
                        onChange={(v) => updateIndex(ctx, ix.id, { kind: v as Index["kind"], ...(v !== "normal" ? { unique: false, method: null } : {}) })}
                        options={[
                          { value: "normal", label: tr("design.normalBTREE") },
                          { value: "fulltext", label: "FULLTEXT" },
                          { value: "spatial", label: "SPATIAL" },
                        ]}
                      />
                    )}
                    {dialect === "postgres" && (
                      <Select
                        className="w-full"
                        value={(ix.method ?? "btree").toLowerCase()}
                        onChange={(v) => updateIndex(ctx, ix.id, { method: v === "btree" ? null : v })}
                        options={f.indexMethods.map((m) => ({ value: m, label: m }))}
                      />
                    )}
                  </td>
                  {f.partialIndex && (
                    <td className="px-0.5">
                      <input
                        value={ix.whereClause ?? ""}
                        spellCheck={false}
                        placeholder="—"
                        className={cn(cellInput, "font-mono text-[12px]")}
                        onChange={(e) => updateIndex(ctx, ix.id, { whereClause: e.target.value || null }, "where")}
                      />
                    </td>
                  )}
                  <td>
                    <RemoveButton title={tr("design.deleteIndexTooltip")} onClick={() => ctx.edit((t) => ({ ...t, indexes: t.indexes.filter((x) => x.id !== ix.id) }))} />
                  </td>
                </Row>
              ))}
            </tbody>
          </table>
        )
      }
      detail={selected && <IndexDetail ctx={ctx} ix={selected} />}
    />
  );
}

function IndexDetail({ ctx, ix }: { ctx: Ctx; ix: Index }) {
  const { d, draft, dialect, f } = ctx;
  const isNew = !d.original?.indexes.some((o) => o.id === ix.id);
  const setParts = (parts: IndexPart[]) => updateIndex(ctx, ix.id, { parts });
  const setPart = (i: number, p: Partial<IndexPart>, key?: string) => updateIndex(ctx, ix.id, { parts: ix.parts.map((x, j) => (j === i ? { ...x, ...p } : x)) }, key ? `p${i}:${key}` : undefined);
  return (
    <div className="flex max-w-[920px] flex-col gap-3">
      <Field label={tr("design.indexColumnsOrder")}>
        <div className="flex flex-col gap-1">
          {ix.parts.map((p, i) => (
            <div key={i} className="flex items-center gap-1.5">
              <span className="w-4 text-right text-[11px] text-faint-foreground">{i + 1}</span>
              {p.column !== null && p.column !== undefined ? (
                <select
                  value={p.column}
                  className={cn(fieldInput, "w-[200px]")}
                  onChange={(e) => setPart(i, { column: e.target.value })}
                >
                  {draft.columns.map((c) => (
                    <option key={c.id} value={c.id}>
                      {c.name}
                    </option>
                  ))}
                </select>
              ) : (
                <input
                  value={p.expression ?? ""}
                  placeholder="lower(email)"
                  spellCheck={false}
                  className={cn(fieldInput, "w-[260px] font-mono text-[12px]")}
                  onChange={(e) => setPart(i, { expression: e.target.value }, "expr")}
                />
              )}
              <Select
                className="h-7 border-input-border bg-input"
                value={p.descending ? "desc" : "asc"}
                onChange={(v) => setPart(i, { descending: v === "desc" })}
                options={[
                  { value: "asc", label: "ASC" },
                  { value: "desc", label: "DESC" },
                ]}
              />
              {f.prefix && p.column && (
                <input
                  value={p.prefix ?? ""}
                  placeholder={tr("design.prefixLength")}
                  title={tr("design.indexOnlyFirstNCharacters")}
                  className={cn(fieldInput, "w-[86px] font-mono text-[12px]")}
                  onChange={(e) => setPart(i, { prefix: e.target.value ? Number(e.target.value) || null : null }, "prefix")}
                />
              )}
              {dialect === "postgres" && (
                <input
                  value={p.opclass ?? ""}
                  placeholder={tr("design.operatorClass")}
                  title={tr("design.nonDefaultOperatorClassLike")}
                  className={cn(fieldInput, "w-[130px] font-mono text-[12px]")}
                  onChange={(e) => setPart(i, { opclass: e.target.value || null }, "opclass")}
                />
              )}
              <Button variant="ghost" size="icon-sm" disabled={i === 0} onClick={() => setParts(swap(ix.parts, i, i - 1))} title={tr("design.moveEarlier")}>
                <ArrowUp />
              </Button>
              <Button variant="ghost" size="icon-sm" disabled={i === ix.parts.length - 1} onClick={() => setParts(swap(ix.parts, i, i + 1))} title={tr("design.moveLater")}>
                <ArrowDown />
              </Button>
              <RemoveButton title={tr("users.remove")} onClick={() => setParts(ix.parts.filter((_, j) => j !== i))} />
            </div>
          ))}
          <div className="flex gap-1">
            <AddButton
              label={tr("design.addColumn")}
              disabled={draft.columns.length === 0}
              onClick={() => {
                const used = new Set(ix.parts.map((p) => p.column));
                const c = draft.columns.find((x) => !used.has(x.id)) ?? draft.columns[0];
                setParts([...ix.parts, { column: c.id }]);
              }}
            />
            <AddButton label={tr("design.addExpression")} onClick={() => setParts([...ix.parts, { column: null, expression: "" }])} />
          </div>
        </div>
      </Field>
      <div className="grid grid-cols-3 gap-4">
        {f.partialIndex && (
          <Field label={tr("design.partialIndexConditionWHERE")}>
            <input
              value={ix.whereClause ?? ""}
              spellCheck={false}
              placeholder="deleted_at IS NULL"
              className={cn(fieldInput, "font-mono text-[12px]")}
              onChange={(e) => updateIndex(ctx, ix.id, { whereClause: e.target.value || null }, "where")}
            />
          </Field>
        )}
        {f.include && (
          <Field label={tr("design.includeExtraColumns")}>
            <ColumnPicker columns={draft.columns} value={ix.include ?? []} onChange={(v) => updateIndex(ctx, ix.id, { include: v })} />
          </Field>
        )}
        {dialect === "mysql" && ix.kind === "normal" && (
          <Field label={tr("design.method")}>
            <Select
              className="h-7 border-input-border bg-input"
              value={(ix.method ?? "BTREE").toUpperCase()}
              onChange={(v) => updateIndex(ctx, ix.id, { method: v === "BTREE" ? null : v })}
              options={f.indexMethods.map((m) => ({ value: m, label: m }))}
            />
          </Field>
        )}
        {dialect === "mysql" && (
          <Field label={tr("design.comment")}>
            <input value={ix.comment ?? ""} className={fieldInput} onChange={(e) => updateIndex(ctx, ix.id, { comment: e.target.value || null }, "comment")} />
          </Field>
        )}
        {f.concurrently && (
          <Field label={tr("design.buildMode")} hint={isNew ? tr("design.concurrentlyDoesntLockWritesBut") : tr("design.onlyAppliesNewIndexes")}>
            <Check
              checked={!!ix.concurrently}
              disabled={!isNew}
              onChange={(v) => updateIndex(ctx, ix.id, { concurrently: v })}
              label="CREATE INDEX CONCURRENTLY"
            />
          </Field>
        )}
      </div>
    </div>
  );
}

// ---- Foreign keys -------------------------------------------------------------------------------

function updateFk(ctx: Ctx, id: string, p: Partial<ForeignKey>, key?: string) {
  ctx.edit((t) => ({ ...t, foreignKeys: t.foreignKeys.map((x) => (x.id === id ? { ...x, ...p } : x)) }), key ? `${id}:${key}` : undefined);
}

function refLabel(fk: ForeignKey) {
  return fk.refSchema ? `${fk.refSchema}.${fk.refTable}` : fk.refTable;
}

function ForeignKeysSection({ ctx }: { ctx: Ctx }) {
  const { tab, d, draft, dialect } = ctx;
  const selected = draft.foreignKeys.find((x) => x.id === d.selected) ?? null;
  return (
    <Split
      toolbar={
        <>
          <AddButton label={tr("design.addForeignKey")} shortcut={SHORTCUT_LABELS.add_row} onClick={() => addItem(tab, d)} />
          <Button variant="ghost" size="icon-sm" disabled={!selected} title={tr("design.deleteForeignKey", { delete_rows: SHORTCUT_LABELS.delete_rows })} onClick={() => deleteSelected(tab, d)}>
            <Trash2 />
          </Button>
          {dialect === "sqlite" && d.catalog && !d.catalog.foreignKeysEnforced && (
            <span className="ml-2 text-[11px] text-faint-foreground">{tr("design.sQLiteConnectionDoesntHavePRAGMA")}</span>
          )}
          {dialect === "mysql" && <span className="ml-2 text-[11px] text-faint-foreground">{tr("design.beforeSavingExistingRowsDont")}</span>}
        </>
      }
      list={
        draft.foreignKeys.length === 0 ? (
          <Empty>{tr("design.noForeignKeysYetPress")}</Empty>
        ) : (
          <table className="w-full border-collapse">
            <thead>
              <tr>
                <Th className="w-[22%]">{tr("common.name")}</Th>
                <Th className="w-[18%]">{tr("design.columns")}</Th>
                <Th className="w-[18%]">{tr("design.references")}</Th>
                <Th className="w-[16%]">{tr("design.referencedColumns")}</Th>
                <Th>{tr("design.update")}</Th>
                <Th>{tr("design.delete")}</Th>
                <Th className="w-8" />
              </tr>
            </thead>
            <tbody>
              {draft.foreignKeys.map((fk) => (
                <Row key={fk.id} selected={d.selected === fk.id} onSelect={() => select(tab.id, fk.id)} isNew={!d.original?.foreignKeys.some((o) => o.id === fk.id)}>
                  <td className="px-0.5">
                    <input
                      value={fk.name}
                      spellCheck={false}
                      placeholder={dialect === "sqlite" ? tr("design.optional") : ""}
                      className={cn(cellInput, "font-medium")}
                      onChange={(e) => updateFk(ctx, fk.id, { name: e.target.value }, "name")}
                    />
                  </td>
                  <td className="truncate px-1.5 text-[12px]">
                    {fk.columns.map((id) => draft.columns.find((c) => c.id === id)?.name ?? "?").join(", ") || <span className="text-destructive">{tr("design.chooseColumns")}</span>}
                  </td>
                  <td className="truncate px-1.5 text-[12px]">{refLabel(fk) || <span className="text-destructive">{tr("transfer.chooseTable")}</span>}</td>
                  <td className="truncate px-1.5 text-[12px]">{fk.refColumns.join(", ")}</td>
                  <td className="px-0.5">
                    <Select className="w-full" value={fk.onUpdate ?? "noAction"} onChange={(v) => updateFk(ctx, fk.id, { onUpdate: v as FkAction })} options={FK_ACTIONS} />
                  </td>
                  <td className="px-0.5">
                    <Select className="w-full" value={fk.onDelete ?? "noAction"} onChange={(v) => updateFk(ctx, fk.id, { onDelete: v as FkAction })} options={FK_ACTIONS} />
                  </td>
                  <td>
                    <RemoveButton title={tr("design.deleteForeign")} onClick={() => ctx.edit((t) => ({ ...t, foreignKeys: t.foreignKeys.filter((x) => x.id !== fk.id) }))} />
                  </td>
                </Row>
              ))}
            </tbody>
          </table>
        )
      }
      detail={selected && <ForeignKeyDetail ctx={ctx} fk={selected} />}
    />
  );
}

function ForeignKeyDetail({ ctx, fk }: { ctx: Ctx; fk: ForeignKey }) {
  const { tab, d, draft, dialect } = ctx;
  const [refCols, setRefCols] = useState<string[]>([]);
  const here = tab.table.schema ?? null;
  const tables: ComboOption[] = (d.catalog?.tables ?? []).map(([schema, name]) => ({
    value: schema && schema !== here ? `${schema}.${name}` : name,
    hint: schema && schema !== here ? undefined : dialect === "mysql" && schema ? schema : undefined,
  }));
  if (draft.name && !tables.some((t) => t.value === draft.name)) tables.unshift({ value: draft.name, hint: tr("design.table") });
  const refSchema = fk.refSchema ?? null;
  useEffect(() => {
    let live = true;
    void loadRefColumns(tab.id, refSchema, fk.refTable).then((c) => live && setRefCols(c));
    return () => {
      live = false;
    };
  }, [tab.id, refSchema, fk.refTable, draft.columns]);
  const pairs = Math.max(fk.columns.length, fk.refColumns.length);
  const setPair = (i: number, local: string | null, ref: string | null) => {
    const columns = [...fk.columns];
    const refColumns = [...fk.refColumns];
    if (local !== null) columns[i] = local;
    if (ref !== null) refColumns[i] = ref;
    updateFk(ctx, fk.id, { columns, refColumns });
  };
  return (
    <div className="flex max-w-[920px] flex-col gap-3">
      <div className="grid grid-cols-3 gap-4">
        <Field label={tr("design.referencedTable")} hint={dialect === "postgres" ? tr("design.writeTablesOtherSchemasSchema") : dialect === "mysql" ? tr("design.writeTablesOtherDatabasesDatabase") : undefined}>
          <Combo
            value={refLabel(fk)}
            options={tables}
            inputClassName={fieldInput}
            placeholder={tr("transfer.chooseTable")}
            onChange={(v) => {
              const dot = dialect === "sqlite" ? -1 : v.indexOf(".");
              const schema = dot > 0 ? v.slice(0, dot) : null;
              const name = dot > 0 ? v.slice(dot + 1) : v;
              updateFk(ctx, fk.id, { refSchema: schema, refTable: name, refColumns: fk.refColumns.map(() => "") }, "ref");
            }}
          />
        </Field>
        <Field label={tr("design.updateUPDATE")}>
          <Select className="h-7 border-input-border bg-input" value={fk.onUpdate ?? "noAction"} onChange={(v) => updateFk(ctx, fk.id, { onUpdate: v as FkAction })} options={FK_ACTIONS} />
        </Field>
        <Field label={tr("design.deleteDELETE")}>
          <Select className="h-7 border-input-border bg-input" value={fk.onDelete ?? "noAction"} onChange={(v) => updateFk(ctx, fk.id, { onDelete: v as FkAction })} options={FK_ACTIONS} />
        </Field>
      </div>
      <Field label={tr("design.columnMapping")}>
        <div className="flex flex-col gap-1">
          {Array.from({ length: pairs }, (_, i) => (
            <div key={i} className="flex items-center gap-1.5">
              <select value={fk.columns[i] ?? ""} className={cn(fieldInput, "w-[200px]")} onChange={(e) => setPair(i, e.target.value, null)}>
                <option value="">{tr("design.columnsTable")}</option>
                {draft.columns.map((c) => (
                  <option key={c.id} value={c.id}>
                    {c.name}
                  </option>
                ))}
              </select>
              <span className="text-faint-foreground">→</span>
              <select value={fk.refColumns[i] ?? ""} className={cn(fieldInput, "w-[200px]")} disabled={!fk.refTable} onChange={(e) => setPair(i, null, e.target.value)}>
                <option value="">{fk.refTable ? tr("design.referencedColumn") : tr("design.chooseTableFirst")}</option>
                {refCols.map((c) => (
                  <option key={c} value={c}>
                    {c}
                  </option>
                ))}
                {fk.refColumns[i] && !refCols.includes(fk.refColumns[i]) && <option value={fk.refColumns[i]}>{fk.refColumns[i]}</option>}
              </select>
              <RemoveButton
                title={tr("design.removePair")}
                onClick={() => updateFk(ctx, fk.id, { columns: fk.columns.filter((_, j) => j !== i), refColumns: fk.refColumns.filter((_, j) => j !== i) })}
              />
            </div>
          ))}
          <AddButton
            label={tr("design.addColumnPair")}
            onClick={() => {
              const c = guessFkColumn(draft.columns, fk.refTable, fk.columns);
              const guess = c && refCols.includes("id") && !fk.refColumns.includes("id") ? "id" : "";
              updateFk(ctx, fk.id, { columns: [...fk.columns, c?.id ?? ""], refColumns: [...fk.refColumns, guess] });
            }}
          />
        </div>
      </Field>
    </div>
  );
}

// ---- Constraints ---------------------------------------------------------------------------------

function ConstraintsSection({ ctx }: { ctx: Ctx }) {
  const { tab, d, draft, dialect, f } = ctx;
  const addUnique = () => {
    const id = newId();
    ctx.edit((t) => ({ ...t, uniques: [...t.uniques, { id, name: dialect === "sqlite" ? "" : `${t.name || "t"}_key${t.uniques.length + 1}`, columns: [] }] }));
    select(tab.id, id);
  };
  return (
    <Split
      toolbar={
        <>
          {f.uniqueConstraints && <AddButton label={tr("design.addUniqueConstraint")} onClick={addUnique} />}
          <AddButton label={tr("design.addCheckConstraint")} shortcut={SHORTCUT_LABELS.add_row} onClick={() => addItem(tab, d)} />
          {dialect === "mysql" && <span className="ml-2 text-[11px] text-faint-foreground">{tr("design.mySQLUniqueConstraintUniqueIndex")}</span>}
        </>
      }
      list={
        <div className="flex flex-col">
          {f.uniqueConstraints && (
            <>
              <div className="sticky top-0 z-10 border-b border-border bg-background px-3 py-1 text-[11.5px] font-medium text-muted-foreground">{tr("design.uniqueConstraintsUNIQUE")}</div>
              {draft.uniques.length === 0 && <Empty>{tr("design.noUniqueConstraints")}</Empty>}
              <table className="w-full border-collapse">
                <tbody>
                  {draft.uniques.map((u) => (
                    <Row key={u.id} selected={d.selected === u.id} onSelect={() => select(tab.id, u.id)} isNew={!d.original?.uniques.some((o) => o.id === u.id)}>
                      <td className="w-[28%] px-0.5">
                        <input
                          value={u.name}
                          spellCheck={false}
                          placeholder={dialect === "sqlite" ? tr("design.optional") : tr("common.name")}
                          className={cn(cellInput, "font-medium")}
                          onChange={(e) => {
                            const name = e.target.value;
                            ctx.edit((t) => ({ ...t, uniques: t.uniques.map((x) => (x.id === u.id ? { ...x, name } : x)) }), `${u.id}:name`);
                          }}
                        />
                      </td>
                      <td className="px-1.5">
                        <ColumnPicker
                          columns={draft.columns}
                          value={u.columns}
                          onChange={(columns) => ctx.edit((t) => ({ ...t, uniques: t.uniques.map((x) => (x.id === u.id ? { ...x, columns } : x)) }))}
                        />
                      </td>
                      <td className="w-8">
                        <RemoveButton onClick={() => ctx.edit((t) => ({ ...t, uniques: t.uniques.filter((x) => x.id !== u.id) }))} />
                      </td>
                    </Row>
                  ))}
                </tbody>
              </table>
            </>
          )}
          <div className="sticky top-0 z-10 border-y border-border bg-background px-3 py-1 text-[11.5px] font-medium text-muted-foreground">{tr("design.checkConstraintsCHECK")}</div>
          {draft.checks.length === 0 && <Empty>{tr("design.noCheckConstraintsPressI")}</Empty>}
          <table className="w-full border-collapse">
            <tbody>
              {draft.checks.map((ck) => (
                <Row key={ck.id} selected={d.selected === ck.id} onSelect={() => select(tab.id, ck.id)} isNew={!d.original?.checks.some((o) => o.id === ck.id)}>
                  <td className="w-[28%] px-0.5">
                    <input
                      value={ck.name}
                      spellCheck={false}
                      placeholder={dialect === "sqlite" ? tr("design.optional") : tr("common.name")}
                      className={cn(cellInput, "font-medium")}
                      onChange={(e) => {
                        const name = e.target.value;
                        ctx.edit((t) => ({ ...t, checks: t.checks.map((x) => (x.id === ck.id ? { ...x, name } : x)) }), `${ck.id}:name`);
                      }}
                    />
                  </td>
                  <td className="px-0.5">
                    <input
                      value={ck.expression}
                      spellCheck={false}
                      placeholder="price >= 0"
                      className={cn(cellInput, "font-mono text-[12px]")}
                      onChange={(e) => {
                        const expression = e.target.value;
                        ctx.edit((t) => ({ ...t, checks: t.checks.map((x) => (x.id === ck.id ? { ...x, expression } : x)) }), `${ck.id}:expr`);
                      }}
                    />
                  </td>
                  <td className="w-8">
                    <RemoveButton onClick={() => ctx.edit((t) => ({ ...t, checks: t.checks.filter((x) => x.id !== ck.id) }))} />
                  </td>
                </Row>
              ))}
            </tbody>
          </table>
        </div>
      }
      detail={null}
    />
  );
}

// ---- Options ------------------------------------------------------------------------------------

function OptionsSection({ ctx }: { ctx: Ctx }) {
  const { d, draft, dialect, f } = ctx;
  const o = draft.options;
  const setOpt = (p: Partial<TableDesign["options"]>, key?: string) => ctx.edit((t) => ({ ...t, options: { ...t.options, ...p } }), key ? `opt:${key}` : undefined);
  const collations = (d.catalog?.collations ?? []).filter(([, cs]) => !o.charset || cs === o.charset).map(([name]) => ({ value: name }));
  return (
    <div className="h-full overflow-auto px-5 py-4">
      <div className="grid max-w-[720px] grid-cols-2 gap-x-6 gap-y-4">
        {f.tableComment && (
          <Field label={tr("design.tableComment")} wide>
            <input value={draft.comment ?? ""} className={fieldInput} onChange={(e) => ctx.edit((t) => ({ ...t, comment: e.target.value || null }), "comment")} />
          </Field>
        )}
        {dialect === "mysql" && (
          <>
            <Field label={tr("design.engineENGINE")}>
              <Combo value={o.engine ?? ""} options={(d.catalog?.engines ?? []).map((v) => ({ value: v }))} inputClassName={fieldInput} onChange={(v) => setOpt({ engine: v || null }, "engine")} />
            </Field>
            <Field label={tr("design.autoINCREMENTStartValue")} hint={tr("design.autoIncrementValueNextNew")}>
              <input value={o.autoIncrement ?? ""} className={cn(fieldInput, "font-mono")} onChange={(e) => setOpt({ autoIncrement: e.target.value || null }, "ai")} />
            </Field>
            <Field label={tr("design.defaultCharacterSet")} hint={tr("design.onlyAffectsColumnsAddedLater")}>
              <Combo value={o.charset ?? ""} options={(d.catalog?.charsets ?? []).map((v) => ({ value: v }))} inputClassName={fieldInput} onChange={(v) => setOpt({ charset: v || null }, "charset")} />
            </Field>
            <Field label={tr("design.defaultCollation")}>
              <Combo value={o.collation ?? ""} options={collations} inputClassName={fieldInput} onChange={(v) => setOpt({ collation: v || null }, "collation")} />
            </Field>
          </>
        )}
        {dialect === "sqlite" && (
          <>
            <Field label="STRICT" hint={tr("design.strictTypesOnlyDeclaredTypes")}>
              <Check checked={!!o.strict} onChange={(v) => setOpt({ strict: v })} label={tr("design.strictTable")} />
            </Field>
            <Field label="WITHOUT ROWID" hint={tr("design.noHiddenRowidPrimaryKey")}>
              <Check checked={!!o.withoutRowid} onChange={(v) => setOpt({ withoutRowid: v })} label="WITHOUT ROWID" />
            </Field>
          </>
        )}
        {dialect === "postgres" && !f.tableComment && <Empty>{tr("design.noOtherOptions")}</Empty>}
      </div>
    </div>
  );
}

// ---- DDL preview ----------------------------------------------------------------------------------

function DdlSection({ ctx }: { ctx: Ctx }) {
  const { tab, d } = ctx;
  const plan = d.plan;
  const [copied, setCopied] = useState(false);
  if (!plan) {
    return (
      <div className="flex h-full items-center justify-center gap-2 text-[12.5px] text-muted-foreground">
        {d.planError ? <ErrorPanel error={d.planError} /> : <Loader2 className="size-4 animate-spin" />}
      </div>
    );
  }
  const statements = plan.statements;
  const empty = statements.length === 0;
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex h-8 shrink-0 items-center gap-2 border-b border-border px-3 text-[12px]">
        <span className="text-muted-foreground">
          {empty
            ? tr("design.noStatementsRun")
            : plan.mode === "stepwise"
              ? tr("design.oneTimeMySQL")
              : plan.mode === "rebuild"
                ? tr("design.rebuildWholeTableSQLiteOne")
                : tr("design.oneTransactionEverythingRollsBack")}
        </span>
        {d.planning && <Loader2 className="size-3.5 animate-spin text-faint-foreground" />}
        <Button
          variant="ghost"
          size="sm"
          className="ml-auto"
          disabled={empty}
          onClick={() => {
            const text = planScript(plan);
            void navigator.clipboard?.writeText(text).then(() => {
              setCopied(true);
              window.setTimeout(() => setCopied(false), 1500);
            });
          }}
        >
          {copied ? <CheckIcon className="text-success" /> : <Copy />}
          {copied ? tr("tabs.copied") : tr("common.copy")}
        </Button>
      </div>
      <div className="min-h-0 flex-1 space-y-2.5 overflow-auto px-3 py-2.5">
        {plan.errors.length > 0 && (
          <div className="rounded-md border border-destructive/40 bg-destructive/5 px-3 py-2 text-[12.5px]">
            <div className="mb-1 flex items-center gap-1.5 font-medium text-destructive">
              <AlertTriangle className="size-3.5" />
              {tr("design.fixTheseBeforeSaving")}</div>
            <ul className="list-disc space-y-0.5 pl-5 text-destructive">
              {plan.errors.map((e, i) => (
                <li key={i}>{e}</li>
              ))}
            </ul>
          </div>
        )}
        {plan.needsUsing.map((u) => (
          <div key={u.column} className="rounded-md border border-warning/50 bg-warning/8 px-3 py-2 text-[12.5px]">
            <div className="mb-1.5">
              {trx("design.columnPostgreSQLCantConvertAutomatic", { name: <span className="font-medium">{u.name}</span>, from: <span className="font-mono">{u.from}</span>, to: <span className="font-mono">{u.to}</span> })}</div>
            <div className="flex items-center gap-2">
              <span className="font-mono text-[12px] text-muted-foreground">USING</span>
              <input
                value={d.using[u.column] ?? ""}
                placeholder={u.suggestion}
                spellCheck={false}
                className={cn(fieldInput, "flex-1 font-mono text-[12px]")}
                onChange={(e) => setUsing(tab.id, u.column, e.target.value)}
              />
              <Button variant="secondary" size="sm" onClick={() => setUsing(tab.id, u.column, u.suggestion)}>
                {tr("design.use", { suggestion: u.suggestion })}
              </Button>
            </div>
          </div>
        ))}
        <PlanNotes plan={plan} />
        {plan.changes.length > 0 && (
          <ul className="flex flex-wrap gap-1 text-[11.5px]">
            {plan.changes.map((c, i) => (
              <li key={i} className={cn("rounded-md border px-1.5 py-px", c.danger ? "border-destructive/40 bg-destructive/8 text-destructive" : "border-border text-muted-foreground")}>
                {c.danger && <AlertTriangle className="mr-1 inline size-3 -translate-y-px" />}
                {c.text}
              </li>
            ))}
          </ul>
        )}
        {empty ? (
          <Empty>{tr("design.tableStructureHasNoChanges")}</Empty>
        ) : (
          <div className="selectable overflow-hidden rounded-md border border-border bg-muted font-mono text-[11.5px] leading-[18px]">
            {statements.map((s, i) => (
              <StatementRow key={i} s={s} index={i + 1} />
            ))}
          </div>
        )}
      </div>
    </div>
  );
}
