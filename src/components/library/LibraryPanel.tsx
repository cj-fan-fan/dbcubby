import { writeText } from "@/lib/clipboard";
import { open as openFile } from "@tauri-apps/plugin-dialog";
import {
  AlertCircle,
  ChevronDown,
  ChevronRight,
  Copy,
  Download,
  FolderInput,
  FolderOpen,
  GraduationCap,
  History,
  Loader2,
  Pencil,
  Play,
  Search,
  SquareArrowOutUpRight,
  Star,
  TextCursorInput,
  Trash2,
  Upload,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { DbIcon } from "@/components/connection/DbIcon";
import { Button } from "@/components/ui/button";
import { confirmAction, promptText } from "@/components/ui/confirm";
import { ContextMenu, ContextMenuContent, ContextMenuItem, ContextMenuSeparator, ContextMenuTrigger } from "@/components/ui/context-menu";
import { api, toDbError } from "@/lib/api";
import { isNotKept, shownKept } from "@/lib/notKept";
import { defaultFavoriteName, SHORTCUT_LABELS } from "@/lib/commands";
import { onHistory } from "@/lib/historyBus";
import { insertStatement, openInNewTab, runStatement, type StatementSource } from "@/lib/library";
import { notesApi } from "@/lib/notes";
import type { Favorite, HistoryEntry } from "@/lib/types";
import { cn, formatCount, formatMs, formatTime } from "@/lib/utils";
import { saveDialog } from "@/lib/saveDialog";
import { useConnections } from "@/stores/connections";
import { favoriteFolders, useFavorites } from "@/stores/favorites";
import { type LibraryPanel as Panel, useUi } from "@/stores/ui";
import { locale, tr } from "@/i18n";

const PAGE = 200;

/** Right-hand panel: query history and favorites. */
export function LibraryPanel() {
  const panel = useUi((s) => s.library);
  const setLibrary = useUi((s) => s.setLibrary);
  if (!panel) return null;
  const tab = (p: Panel, label: string, Icon: typeof History) => (
    <button
      role="tab"
      aria-selected={panel === p}
      onClick={() => setLibrary(p)}
      title={`${label} (${SHORTCUT_LABELS[p]})`}
      className={cn(
        "flex h-[22px] items-center gap-1 rounded-[5px] px-2 text-xs",
        panel === p ? "bg-active text-foreground" : "text-muted-foreground hover:bg-hover hover:text-foreground",
      )}
    >
      <Icon className="size-3.5" />
      {label}
    </button>
  );
  return (
    <div className="flex h-full min-w-0 flex-col bg-sidebar text-sidebar-foreground">
      <div data-tauri-drag-region className="flex h-10 shrink-0 items-center gap-1 border-b border-border px-2">
        <div role="tablist" className="flex items-center gap-0.5">
          {tab("history", tr("library.history"), History)}
          {tab("favorites", tr("palette.favorites"), Star)}
        </div>
        <button
          onClick={() => setLibrary(null)}
          title={tr("common.close")}
          className="ml-auto flex size-6 items-center justify-center rounded-md text-muted-foreground hover:bg-hover hover:text-foreground"
        >
          <X className="size-3.5" />
        </button>
      </div>
      {panel === "history" ? <HistoryView /> : <FavoritesView />}
    </div>
  );
}

function SearchBox({
  value,
  onChange,
  placeholder,
  autoFocus,
}: {
  value: string;
  onChange: (v: string) => void;
  placeholder: string;
  autoFocus?: boolean;
}) {
  return (
    <div className="relative min-w-0 flex-1">
      <Search className="pointer-events-none absolute top-1/2 left-2 size-3.5 -translate-y-1/2 text-faint-foreground" />
      <input
        value={value}
        autoFocus={autoFocus}
        onChange={(e) => onChange(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Escape" && value) {
            e.stopPropagation();
            onChange("");
          }
        }}
        placeholder={placeholder}
        spellCheck={false}
        className="h-[26px] w-full rounded-md border border-transparent bg-active pr-6 pl-7 text-[12.5px] placeholder:text-faint-foreground focus:border-primary/60 focus:bg-input focus:ring-[3px] focus:ring-primary/15"
      />
      {value && (
        <button
          className="absolute top-1/2 right-1.5 -translate-y-1/2 rounded-full p-0.5 text-faint-foreground hover:text-foreground"
          onClick={() => onChange("")}
          title={tr("sidebar.clear")}
        >
          <X className="size-3" />
        </button>
      )}
    </div>
  );
}

function oneLine(s: string) {
  return s.replace(/\s+/g, " ").trim();
}

// ---- History -----------------------------------------------------------------------------

function historySource(e: HistoryEntry): StatementSource {
  return { statement: e.statement, kind: e.kind, connId: e.connId, database: e.database };
}

function HistoryView() {
  const configs = useConnections((s) => s.configs);
  const [search, setSearch] = useState("");
  const [connId, setConnId] = useState("");
  const [entries, setEntries] = useState<HistoryEntry[]>([]);
  const [loading, setLoading] = useState(false);
  const [more, setMore] = useState(false);
  const [selected, setSelected] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  const query = useRef({ search, connId });
  query.current = { search, connId };
  const list = useRef<HTMLDivElement>(null);

  const load = useCallback(async (append: boolean, beforeId?: number) => {
    const q = query.current;
    setLoading(true);
    try {
      const page = await api.historyList({
        search: q.search.trim() || null,
        connId: q.connId || null,
        beforeId: append ? (beforeId ?? null) : null,
        limit: PAGE,
      });
      // A newer query was started meanwhile.
      if (q !== query.current && (q.search !== query.current.search || q.connId !== query.current.connId)) return;
      setEntries((old) => (append ? [...old, ...page] : page));
      setMore(page.length === PAGE);
      setError(null);
    } catch (e) {
      setError(toDbError(e).message);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    const t = window.setTimeout(() => void load(false), search ? 180 : 0);
    return () => window.clearTimeout(t);
  }, [search, connId, load]);

  // New executions: the backend writes in the background.
  useEffect(() => {
    let t: number | undefined;
    const off = onHistory(() => {
      window.clearTimeout(t);
      t = window.setTimeout(() => void load(false), 350);
    });
    return () => {
      off();
      window.clearTimeout(t);
    };
  }, [load]);

  const current = entries.find((e) => e.id === selected) ?? null;
  const byConn = useMemo(() => Object.fromEntries(configs.map((c) => [c.id, c])), [configs]);

  const move = (delta: number) => {
    if (entries.length === 0) return;
    const i = entries.findIndex((e) => e.id === selected);
    const next = entries[Math.max(0, Math.min(entries.length - 1, i < 0 ? 0 : i + delta))];
    setSelected(next.id);
    list.current?.querySelector(`[data-id="${next.id}"]`)?.scrollIntoView({ block: "nearest" });
  };

  return (
    <>
      <div className="flex shrink-0 flex-col gap-1.5 p-2">
        <SearchBox value={search} onChange={setSearch} placeholder={tr("library.searchStatementsRan")} autoFocus />
        <label className="relative flex items-center">
          <select
            value={connId}
            onChange={(e) => setConnId(e.target.value)}
            className="h-[24px] w-full appearance-none rounded-md border border-border bg-transparent pr-6 pl-2 text-xs text-foreground hover:bg-hover"
            title={tr("library.showOneConnectionOnly")}
          >
            <option value="">{tr("library.allConnectionsTitle")}</option>
            {configs.map((c) => (
              <option key={c.id} value={c.id}>
                {c.name}
              </option>
            ))}
          </select>
          <ChevronDown className="pointer-events-none absolute right-1.5 size-3 text-muted-foreground" />
        </label>
      </div>
      <div
        ref={list}
        role="listbox"
        tabIndex={0}
        aria-label={tr("palette.queryHistory")}
        className="min-h-0 flex-1 overflow-auto px-1.5 pb-2 outline-none"
        onKeyDown={(e) => {
          if (e.key === "ArrowDown" || e.key === "ArrowUp") {
            e.preventDefault();
            move(e.key === "ArrowDown" ? 1 : -1);
          } else if (e.key === "Enter" && current) {
            e.preventDefault();
            // 1.17.0: an entry whose statement held a password has none to insert.
            if (historyActions(current).includes("insert")) insertStatement(historySource(current));
          }
        }}
      >
        {entries.map((e) => (
          <ContextMenu key={e.id}>
            <ContextMenuTrigger asChild>
              <div
                data-id={e.id}
                role="option"
                aria-selected={e.id === selected}
                onMouseDown={() => setSelected(e.id)}
                onDoubleClick={() => {
                  if (historyActions(e).includes("insert")) insertStatement(historySource(e));
                }}
                title={historyActions(e).includes("insert") ? tr("library.doubleClickInsertIntoEditor") : undefined}
                className={cn(
                  "mb-px cursor-default rounded-md px-2 py-1.5",
                  e.id === selected ? "bg-selection" : "hover:bg-hover",
                )}
              >
                <div className="flex min-w-0 items-center gap-1.5 text-[11px] text-muted-foreground">
                  <DbIcon kind={e.kind} className="size-3" muted={!byConn[e.connId]} />
                  <span className="truncate">
                    {byConn[e.connId]?.name ?? e.connName}
                    {e.database ? ` · ${e.database}` : ""}
                  </span>
                  <span className="ml-auto shrink-0 tabular-nums">{formatTime(e.executedAt)}</span>
                </div>
                <HistoryStatement entry={e} />
                <div className="mt-0.5 flex items-center gap-1 text-[10.5px] text-faint-foreground tabular-nums">
                  {e.plan && <PlanBadge tag={e.plan} />}
                  {e.params && e.params.length > 0 && (
                    <span className="shrink-0 rounded bg-muted px-1 text-muted-foreground" title={tr("library.ranParametersSelectSeeTheir")}>
                      {tr("library.parameters", { paramsCount: e.params.length })}</span>
                  )}
                  {e.ok ? (
                    <span>{historyMeta(e)}</span>
                  ) : (
                    <span className="flex min-w-0 items-center gap-1 text-destructive">
                      <AlertCircle className="size-3 shrink-0" />
                      <span className="truncate">{shownKept(e.error)}</span>
                    </span>
                  )}
                </div>
              </div>
            </ContextMenuTrigger>
            <ContextMenuContent>
              <HistoryMenu entry={e} onDeleted={() => setEntries((l) => l.filter((x) => x.id !== e.id))} />
            </ContextMenuContent>
          </ContextMenu>
        ))}
        {loading && entries.length === 0 && (
          <div className="flex justify-center py-6 text-muted-foreground">
            <Loader2 className="size-4 animate-spin" />
          </div>
        )}
        {!loading && entries.length === 0 && (
          <div className="px-3 py-8 text-center text-xs leading-relaxed text-faint-foreground">
            {error ?? (search || connId ? tr("library.noMatchingEntries") : tr("library.nothingRunYetStatementsRun"))}
          </div>
        )}
        {more && (
          <button
            className="mx-auto mt-1 block rounded-md px-3 py-1 text-xs text-primary hover:bg-hover disabled:opacity-50"
            disabled={loading}
            onClick={() => void load(true, entries[entries.length - 1]?.id)}
          >
            {loading ? tr("common.loading") : tr("library.loadEarlierEntries")}
          </button>
        )}
      </div>
      {current && (
        <Preview
          title={byConn[current.connId]?.name ?? current.connName}
          subtitle={[current.plan, current.database, formatTime(current.executedAt), current.ok ? historyMeta(current) : null]
            .filter(Boolean)
            .join(" · ")}
          kind={current.kind}
          statement={shownKept(current.statement)}
          params={current.params ?? null}
          error={current.ok ? null : (shownKept(current.error) ?? null)}
          onClose={() => setSelected(null)}
          actions={historyActions(current).includes("insert") ? <HistoryActions entry={current} /> : null}
        />
      )}
    </>
  );
}

/** Execution plans in the history: EXPLAIN (estimate) or ANALYZE (run, rolled back). */
function PlanBadge({ tag }: { tag: "EXPLAIN" | "ANALYZE" }) {
  return (
    <span
      className={cn(
        "shrink-0 rounded-[3px] border px-1 font-mono text-[9.5px] leading-[14px] font-medium",
        tag === "ANALYZE" ? "border-warning/50 text-warning" : "border-primary/40 text-primary",
      )}
      title={tag === "ANALYZE" ? tr("library.queryPlanAnalyzedChangesRolled") : tr("library.queryPlanEstimatedStatementDidnt")}
    >
      {tag}
    </span>
  );
}

function historyMeta(e: HistoryEntry): string {
  const parts = [formatMs(e.elapsedMs)];
  if (e.affected !== null) parts.push(tr("library.rowsAffected", { affected: formatCount(e.affected) }));
  else if (e.rows !== null) parts.push(tr("library.rows", { rows: `${formatCount(e.rows)}${e.hasMore ? "+" : ""}` }));
  return parts.join(" · ");
}

function saveAsFavorite(e: HistoryEntry) {
  const cfg = useConnections.getState().getConfig(e.connId);
  useUi.getState().setFavoriteDraft({
    id: "",
    name: defaultFavoriteName(e.statement),
    folder: null,
    connId: cfg ? e.connId : null,
    connName: cfg?.name ?? e.connName,
    kind: e.kind,
    statement: e.statement,
  });
}

type HistoryAction = "insert" | "open" | "copy" | "favorite" | "delete";

/** What can be done with a history entry. 1.17.0: one whose statement held a password wasn't
 * kept, so there is nothing to insert, open, copy or save: only removing the entry is left. */
export function historyActions(e: HistoryEntry): HistoryAction[] {
  return isNotKept(e.statement) ? ["delete"] : ["insert", "open", "copy", "favorite", "delete"];
}

/** The statement in the list: its first lines, or, not kept, the UI's words for that. */
export function HistoryStatement({ entry }: { entry: HistoryEntry }) {
  if (isNotKept(entry.statement)) {
    return <div className="mt-0.5 text-[11.5px] leading-[1.45] text-muted-foreground italic">{shownKept(entry.statement)}</div>;
  }
  return <div className="mt-0.5 line-clamp-2 font-mono text-[11.5px] leading-[1.45] [overflow-wrap:anywhere]">{oneLine(entry.statement)}</div>;
}

/** The preview's buttons (none for an entry not kept). */
export function HistoryActions({ entry }: { entry: HistoryEntry }) {
  const can = historyActions(entry);
  if (!can.includes("insert")) return null;
  return (
    <>
      <Button size="sm" onClick={() => insertStatement(historySource(entry))} title={tr("library.insertIntoCurrentEditorDouble")}>
        <TextCursorInput />
        {tr("library.insert")}</Button>
      <Button size="sm" variant="secondary" onClick={() => openInNewTab(historySource(entry))}>
        <SquareArrowOutUpRight />
        {tr("library.newTab")}</Button>
      <Button size="sm" variant="ghost" title={tr("library.favorite", { save_favorite: SHORTCUT_LABELS.save_favorite })} onClick={() => saveAsFavorite(entry)}>
        <Star />
        {tr("library.favoriteLabel")}</Button>
    </>
  );
}

function HistoryMenu({ entry, onDeleted }: { entry: HistoryEntry; onDeleted: () => void }) {
  const remove = (
    <ContextMenuItem destructive onSelect={() => void api.historyDelete(entry.id).then(onDeleted).catch(() => {})}>
      <Trash2 />
      {tr("library.deleteEntry")}</ContextMenuItem>
  );
  if (!historyActions(entry).includes("insert")) return remove;
  return (
    <>
      <ContextMenuItem onSelect={() => insertStatement(historySource(entry))}>
        <TextCursorInput />
        {tr("library.insertIntoEditor")}</ContextMenuItem>
      <ContextMenuItem onSelect={() => openInNewTab(historySource(entry))}>
        <SquareArrowOutUpRight />
        {tr("library.openNewTab")}</ContextMenuItem>
      <ContextMenuItem onSelect={() => void writeText(entry.statement).catch(() => {})}>
        <Copy />
        {tr("library.copyStatement")}</ContextMenuItem>
      <ContextMenuItem onSelect={() => saveAsFavorite(entry)}>
        <Star />
        {tr("library.addFavorites")}</ContextMenuItem>
      <ContextMenuSeparator />
      {remove}
    </>
  );
}

const PARAM_TYPE_LABEL: Record<string, string> = { get text() { return tr("library.textKind"); }, get number() { return tr("library.number"); }, get bool() { return tr("library.boolean"); }, get datetime() { return tr("library.dateTime"); }, null: "NULL" };

function Preview({
  title,
  subtitle,
  kind,
  statement,
  params,
  error,
  actions,
  onClose,
}: {
  title: string;
  subtitle: string;
  kind: Favorite["kind"];
  statement: string;
  /** Placeholder values the statement ran with (kept apart from it, as they were bound). */
  params?: HistoryEntry["params"];
  error?: string | null;
  actions: React.ReactNode;
  onClose: () => void;
}) {
  return (
    <div className="flex max-h-[45%] min-h-28 shrink-0 flex-col border-t border-border bg-background">
      <div className="flex items-center gap-1.5 px-3 pt-2 text-[11.5px]">
        <DbIcon kind={kind} className="size-3.5" />
        <span className="truncate font-medium">{title}</span>
        <button
          onClick={onClose}
          title={tr("library.closePreview")}
          className="ml-auto flex size-5 shrink-0 items-center justify-center rounded text-muted-foreground hover:bg-hover hover:text-foreground"
        >
          <X className="size-3" />
        </button>
      </div>
      {subtitle && <div className="truncate px-3 text-[11px] text-muted-foreground">{subtitle}</div>}
      <pre className="selectable mx-3 mt-1.5 min-h-0 flex-1 overflow-auto rounded-md border border-border bg-muted px-2 py-1.5 font-mono text-[11.5px] leading-[1.5] [overflow-wrap:anywhere] whitespace-pre-wrap">
        {statement}
      </pre>
      {params && params.length > 0 && (
        <div className="selectable mx-3 mt-1.5 max-h-24 shrink-0 overflow-auto text-[11px]">
          <div className="mb-0.5 text-muted-foreground">{tr("library.parametersTitle")}</div>
          {params.map((p) => (
            <div key={p.name} className="flex min-w-0 gap-1.5 font-mono leading-[1.5]">
              <span className="shrink-0 text-muted-foreground">{p.name.startsWith("$") || p.name.startsWith("?") ? p.name : `:${p.name}`}</span>
              <span className="truncate">{p.type === "null" ? "NULL" : p.value}</span>
              <span className="ml-auto shrink-0 font-sans text-faint-foreground">{PARAM_TYPE_LABEL[p.type] ?? p.type}</span>
            </div>
          ))}
        </div>
      )}
      {error && <div className="selectable mx-3 mt-1 line-clamp-3 text-[11px] text-destructive">{error}</div>}
      {actions && <div className="flex flex-wrap items-center gap-1.5 px-3 py-2">{actions}</div>}
    </div>
  );
}

// ---- Favorites ---------------------------------------------------------------------------

function favoriteSource(f: Favorite): StatementSource {
  return { statement: f.statement, kind: f.kind, connId: f.connId ?? null };
}

function FavoritesView() {
  const { list, loaded, load } = useFavorites();
  const configs = useConnections((s) => s.configs);
  const [search, setSearch] = useState("");
  const [selected, setSelected] = useState<string | null>(null);
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  const [status, setStatus] = useState<{ text: string; error?: boolean } | null>(null);

  useEffect(() => {
    if (!loaded) void load();
  }, [loaded, load]);

  const byConn = useMemo(() => Object.fromEntries(configs.map((c) => [c.id, c])), [configs]);
  const q = search.trim().toLowerCase();
  const filtered = useMemo(
    () =>
      list
        .filter(
          (f) =>
            !q ||
            [f.name, f.statement, f.folder ?? "", f.connName ?? ""].some((s) => s.toLowerCase().includes(q)),
        )
        .sort((a, b) => a.name.localeCompare(b.name, locale())),
    [list, q],
  );
  const folders = favoriteFolders(filtered);
  const loose = filtered.filter((f) => !f.folder);
  const current = list.find((f) => f.id === selected) ?? null;

  const flash = (text: string, error = false) => {
    setStatus({ text, error });
    window.setTimeout(() => setStatus((s) => (s?.text === text ? null : s)), 4000);
  };

  const exportAll = async () => {
    try {
      const path = await saveDialog({
        defaultPath: "db-client-favorites.json",
        filters: [{ name: "JSON", extensions: ["json"] }],
      });
      if (!path) return;
      const n = await api.favoritesExport(path);
      flash(tr("library.exportedFavorites", { n }));
    } catch (e) {
      flash(toDbError(e).message, true);
    }
  };

  const importFile = async () => {
    try {
      const path = await openFile({ multiple: false, filters: [{ name: "JSON", extensions: ["json"] }] });
      if (!path || Array.isArray(path)) return;
      const r = await api.favoritesImport(path);
      await load();
      flash(r.skipped ? tr("library.importedSkippedAlreadyThere", { added: r.added, skipped: r.skipped }) : tr("library.imported", { added: r.added }));
    } catch (e) {
      flash(toDbError(e).message, true);
    }
  };

  const item = (f: Favorite, nested: boolean) => (
    <ContextMenu key={f.id}>
      <ContextMenuTrigger asChild>
        <div
          role="option"
          aria-selected={f.id === selected}
          onMouseDown={() => setSelected(f.id)}
          onDoubleClick={() => insertStatement(favoriteSource(f))}
          title={tr("library.doubleClickInsertIntoEditor")}
          className={cn(
            "mb-px cursor-default rounded-md py-1 pr-2",
            nested ? "pl-6" : "pl-2",
            f.id === selected ? "bg-selection" : "hover:bg-hover",
          )}
        >
          <div className="flex min-w-0 items-center gap-1.5 text-[12.5px]">
            <Star className="size-3 shrink-0 fill-warning text-warning" />
            <span className="truncate">{f.name}</span>
            <span className="ml-auto flex shrink-0 items-center gap-1 text-[10.5px] text-faint-foreground">
              <DbIcon kind={f.kind} className="size-3" muted />
              {f.connId ? (byConn[f.connId]?.name ?? f.connName ?? tr("library.deletedConnection")) : tr("palette.global")}
            </span>
          </div>
          <div className="mt-0.5 truncate pl-[18px] font-mono text-[11px] text-muted-foreground">{oneLine(f.statement)}</div>
        </div>
      </ContextMenuTrigger>
      <ContextMenuContent>
        <FavoriteMenu fav={f} folders={favoriteFolders(list)} onDone={flash} />
      </ContextMenuContent>
    </ContextMenu>
  );

  return (
    <>
      <div className="flex shrink-0 items-center gap-1 p-2">
        <SearchBox value={search} onChange={setSearch} placeholder={tr("library.searchFavorites")} autoFocus />
        <button
          onClick={() => void importFile()}
          title={tr("library.importJSONFile")}
          className="flex size-[26px] shrink-0 items-center justify-center rounded-md text-muted-foreground hover:bg-hover hover:text-foreground"
        >
          <Upload className="size-3.5" />
        </button>
        <button
          onClick={() => void exportAll()}
          title={tr("library.exportAllFavoritesJSON")}
          disabled={list.length === 0}
          className="flex size-[26px] shrink-0 items-center justify-center rounded-md text-muted-foreground hover:bg-hover hover:text-foreground disabled:opacity-40"
        >
          <Download className="size-3.5" />
        </button>
      </div>
      <div role="listbox" aria-label={tr("palette.favorites")} className="min-h-0 flex-1 overflow-auto px-1.5 pb-2">
        {loose.map((f) => item(f, false))}
        {folders.map((folder) => {
          const open = !collapsed.has(folder) || !!q;
          const inside = filtered.filter((f) => f.folder === folder);
          return (
            <div key={folder}>
              <button
                className="flex h-[24px] w-full items-center gap-1 rounded-md px-1 text-[12px] text-muted-foreground hover:bg-hover hover:text-foreground"
                onClick={() =>
                  setCollapsed((s) => {
                    const n = new Set(s);
                    if (n.has(folder)) n.delete(folder);
                    else n.add(folder);
                    return n;
                  })
                }
              >
                {open ? <ChevronDown className="size-3" /> : <ChevronRight className="size-3" />}
                <FolderOpen className="size-3.5" />
                <span className="truncate font-medium">{folder}</span>
                <span className="ml-auto text-[10.5px] text-faint-foreground">{inside.length}</span>
              </button>
              {open && inside.map((f) => item(f, true))}
            </div>
          );
        })}
        {loaded && filtered.length === 0 && (
          <div className="px-3 py-8 text-center text-xs leading-relaxed text-faint-foreground">
            {q ? tr("library.noMatchingFavorites") : tr("library.noFavoritesYetEditorPress", { save_favorite: SHORTCUT_LABELS.save_favorite })}
          </div>
        )}
      </div>
      {status && (
        <div className={cn("shrink-0 border-t border-border px-3 py-1.5 text-xs", status.error ? "text-destructive" : "text-muted-foreground")}>
          {status.text}
        </div>
      )}
      {current && (
        <Preview
          title={current.name}
          subtitle={[
            current.folder,
            current.connId ? (byConn[current.connId]?.name ?? current.connName) : tr("library.globalAllConnectionsKind"),
          ]
            .filter(Boolean)
            .join(" · ")}
          kind={current.kind}
          statement={current.statement}
          onClose={() => setSelected(null)}
          actions={
            <>
              <Button size="sm" onClick={() => insertStatement(favoriteSource(current))}>
                <TextCursorInput />
                {tr("library.insert")}</Button>
              <Button size="sm" variant="secondary" onClick={() => runStatement(favoriteSource(current))} title={tr("library.runConnection")}>
                <Play />
                {tr("common.run")}</Button>
              <Button size="sm" variant="ghost" onClick={() => useUi.getState().setFavoriteDraft({ ...current })}>
                <Pencil />
                {tr("common.edit")}</Button>
            </>
          }
        />
      )}
    </>
  );
}

/**
 * 给 AI 当示例 (1.8.0): the favorite becomes an example query in its database's notes, with a
 * sentence on what it answers; AI agents see it in get_notes.
 */
async function addAsExample(fav: Favorite, onDone: (t: string, error?: boolean) => void) {
  if (!fav.connId) return;
  const conns = useConnections.getState();
  const cfg = conns.getConfig(fav.connId);
  if (!cfg) return onDone(tr("library.favoritesConnectionNoLongerExists"), true);
  let database =
    conns.defaultDatabase(fav.connId) ?? (cfg.kind === "sqlite" ? "main" : cfg.kind === "redis" ? (cfg.database ?? "0") : cfg.kind === "postgres" ? "postgres" : null);
  const known = conns.databases[fav.connId] ?? [];
  if (!database || known.length > 1) {
    const picked = await promptText({
      title: tr("library.useAIExample"),
      confirmLabel: tr("library.useAIExample"),
      message: tr("library.whichDatabaseDoesStatementBelong", { name: cfg.name }),
      label: tr("library.database"),
      initial: database ?? "",
      mono: true,
      presets: known.slice(0, 12).map((d) => ({ label: d, value: d })),
      validate: (v) => (v.trim() ? null : tr("library.chooseDatabase")),
    });
    if (picked === null) return;
    database = picked.trim();
  }
  const note = await promptText({
    title: tr("library.useAIExample"),
    message: tr("library.becomesExampleQueryAIAgents", { name: fav.name, database }),
    label: tr("library.oneSentenceWhatQuestionAnswers"),
    placeholder: tr("library.eGDailyTotalPaid"),
    confirmLabel: tr("library.addExample"),
  });
  if (note === null) return;
  try {
    await notesApi.saveExample(fav.connId, database, { id: "", favoriteId: fav.id, title: fav.name, sql: fav.statement, note });
    onDone(tr("library.addedExampleQueries", { database }));
  } catch (e) {
    onDone(toDbError(e).message, true);
  }
}

function FavoriteMenu({ fav, folders, onDone }: { fav: Favorite; folders: string[]; onDone: (t: string, error?: boolean) => void }) {
  const save = useFavorites((s) => s.save);
  const remove = useFavorites((s) => s.remove);
  const run = (p: Promise<unknown>) => p.catch((e) => onDone(toDbError(e).message, true));
  return (
    <>
      <ContextMenuItem onSelect={() => insertStatement(favoriteSource(fav))}>
        <TextCursorInput />
        {tr("library.insertIntoEditor")}</ContextMenuItem>
      <ContextMenuItem onSelect={() => runStatement(favoriteSource(fav))}>
        <Play />
        {tr("common.run")}</ContextMenuItem>
      <ContextMenuItem onSelect={() => openInNewTab(favoriteSource(fav))}>
        <SquareArrowOutUpRight />
        {tr("library.openNewTab")}</ContextMenuItem>
      <ContextMenuSeparator />
      <ContextMenuItem
        onSelect={async () => {
          const name = await promptText({
            title: tr("library.renameFavorite"),
            label: tr("library.name"),
            initial: fav.name,
            confirmLabel: tr("library.rename"),
            validate: (v) => (v.trim() ? null : tr("library.nameCantEmpty")),
          });
          if (name !== null && name.trim() !== fav.name) await run(save({ ...fav, name }));
        }}
      >
        <Pencil />
        {tr("sidebar.rename")}</ContextMenuItem>
      <ContextMenuItem
        onSelect={async () => {
          const folder = await promptText({
            title: tr("library.moveFolder"),
            message: tr("library.enterFolderNameNewOne"),
            label: tr("library.folder"),
            initial: fav.folder ?? "",
            confirmLabel: tr("library.move"),
            presets: [...folders.map((f) => ({ label: f, value: f })), { label: tr("library.noFolder"), value: "" }],
          });
          if (folder !== null && (folder.trim() || null) !== (fav.folder ?? null)) {
            await run(save({ ...fav, folder: folder.trim() || null }));
          }
        }}
      >
        <FolderInput />
        {tr("library.moveFolderMenu")}</ContextMenuItem>
      <ContextMenuItem onSelect={() => useUi.getState().setFavoriteDraft({ ...fav })}>
        <Pencil />
        {tr("library.edit")}</ContextMenuItem>
      <ContextMenuItem onSelect={() => void writeText(fav.statement).catch(() => {})}>
        <Copy />
        {tr("library.copyStatement")}</ContextMenuItem>
      <ContextMenuItem
        disabled={!fav.connId}
        title={fav.connId ? undefined : tr("library.globalFavoritesDontBelongDatabase")}
        onSelect={() => void addAsExample(fav, onDone)}
      >
        <GraduationCap />
        {tr("library.useAi")}</ContextMenuItem>
      <ContextMenuSeparator />
      <ContextMenuItem
        destructive
        onSelect={async () => {
          const ok = await confirmAction({
            title: tr("library.deleteFavorite"),
            message: tr("library.deleteFavoriteName", { name: fav.name }),
            detail: fav.statement,
            confirmLabel: tr("sidebar.delete"),
            tone: "danger",
          });
          if (ok) await run(remove(fav.id));
        }}
      >
        <Trash2 />
        {tr("sidebar.delete")}</ContextMenuItem>
    </>
  );
}
