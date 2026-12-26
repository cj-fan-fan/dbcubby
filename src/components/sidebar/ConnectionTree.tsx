import { writeText } from "@/lib/clipboard";
import {
  Activity,
  ArchiveRestore,
  AlertCircle,
  AlertTriangle,
  Braces,
  Check,
  ChevronRight,
  Clock,
  Copy,
  CopyPlus,
  Database,
  DatabaseBackup,
  Diff,
  Download,
  Eraser,
  Eye,
  FileInput,
  Camera,
  GitCompareArrows,
  FileOutput,
  FolderClosed,
  FolderOpen,
  KeyRound,
  Loader2,
  Network,
  NotebookText,
  Pencil,
  PencilRuler,
  Plug,
  Plus,
  RefreshCw,
  ShieldCheck,
  SquareTerminal,
  MessagesSquare,
  SearchCode,
  Stethoscope,
  Table2,
  Terminal,
  LayoutGrid,
  Trash2,
  Unplug,
  Upload,
  Waypoints,
  Sparkles,
} from "lucide-react";
import { Fragment, memo, useEffect, useMemo, useRef, useState } from "react";

import { DbIcon } from "@/components/connection/DbIcon";
import { isHostKeyChanged } from "@/components/connection/HostKeyDialog";
import {
  ContextMenu,
  ContextMenuContent,
  ContextMenuItem,
  ContextMenuSeparator,
  ContextMenuSub,
  ContextMenuSubContent,
  ContextMenuSubTrigger,
  ContextMenuTrigger,
} from "@/components/ui/context-menu";
import { confirmAction, confirmWithOption } from "@/components/ui/confirm";
import { type DatagenTarget, useTransfers } from "@/stores/transfers";
import { api, toDbError } from "@/lib/api";
import { labelHex } from "@/lib/colors";
import { datagenBlocked } from "@/lib/datagenGuard";
import { openDbNotes, openFindInDatabase, runCommand, SHORTCUT_LABELS } from "@/lib/commands";
import { useNovice } from "@/stores/novice";
import { isDesignable } from "@/lib/designable";
import { bytesText, dbIndex, escapeGlob, type KeyFolder, keyTree, sameBytes, typeInfo } from "@/lib/redis";
import type { ConnectionConfig, MissingFile, ScannedKey, TableInfo, TableRef } from "@/lib/types";
import { cn, formatBytes, formatCount } from "@/lib/utils";
import {
  hasSystemDatabases,
  nodeKey,
  schemasKey,
  sshChainText,
  tablesKey,
  useConnections,
  visibleDatabases,
} from "@/stores/connections";
import { mongoFindText, selectStarSql, placeNow, useTabs } from "@/stores/tabs";
import { seenOf } from "@/lib/place";
import type { TableOpKind } from "@/stores/tableOps";
import { useUi } from "@/stores/ui";
import { firstLines, notesApi } from "@/lib/notes";
import { wakesOnConnect } from "@/lib/project";
import { useNotes } from "@/stores/notes";
import { tr } from "@/i18n";

/** Leaves listed per folder; the filter narrows bigger ones. */
const MAX_FOLDER_KEYS = 1000;

type Row =
  | { type: "conn"; key: string; depth: number; cfg: ConnectionConfig; open: boolean }
  | {
      type: "db";
      key: string;
      depth: number;
      connId: string;
      db: string;
      open: boolean;
      /** Redis: keys in the database (INFO keyspace). */
      count?: number;
      redis?: boolean;
    }
  | {
      type: "folder";
      key: string;
      depth: number;
      connId: string;
      db: string;
      prefix: string;
      name: string;
      count: number;
      open: boolean;
    }
  | { type: "key"; key: string; depth: number; connId: string; db: string; item: ScannedKey; label: string }
  | { type: "more"; key: string; depth: number; connId: string; db: string; loaded: number; loading: boolean }
  | { type: "schema"; key: string; depth: number; connId: string; db: string; schema: string; open: boolean }
  | { type: "table"; key: string; depth: number; connId: string; table: TableRef; info: TableInfo }
  | {
      type: "status";
      key: string;
      depth: number;
      text: string;
      tone: "muted" | "error";
      retry?: () => void;
      action?: { label: string; run: () => void };
    };

type State = ReturnType<typeof useConnections.getState>;

function buildRows(s: State, filter: string): Row[] {
  const f = filter.trim().toLowerCase();
  const rows: Row[] = [];

  const tableRows = (connId: string, db: string, schema: string | null, depth: number, parentKey: string): Row[] => {
    const out: Row[] = [];
    const list = s.tables[tablesKey(connId, db, schema)];
    if (s.loading[parentKey]) {
      if (!f) out.push({ type: "status", key: `${parentKey}:loading`, depth, text: tr("layout.loading"), tone: "muted" });
      return out;
    }
    const err = s.nodeErrors[parentKey];
    if (err) {
      if (!f) out.push({ type: "status", key: `${parentKey}:err`, depth, text: err.message, tone: "error" });
      return out;
    }
    if (!list) return out;
    const cfg = s.getConfig(connId);
    // Mongo's own bookkeeping (system.views, system.profile…) follows the system-databases switch.
    const hideSystem = cfg?.kind === "mongodb" && !cfg.showSystemDatabases;
    for (const info of list) {
      if (hideSystem && info.name.startsWith("system.")) continue;
      if (f && !info.name.toLowerCase().includes(f)) continue;
      const table: TableRef = { database: db, schema, name: info.name };
      out.push({ type: "table", key: nodeKey.table(connId, table), depth, connId, table, info });
    }
    if (!f && list.length === 0) {
      const mongo = cfg?.kind === "mongodb";
      out.push({ type: "status", key: `${parentKey}:empty`, depth, text: mongo ? tr("sidebar.noCollections") : tr("sidebar.noTables"), tone: "muted" });
    }
    return out;
  };

  /** Redis key rows of one database: folders by separator, then a "load more" row. */
  const keyRows = (cfg: ConnectionConfig, db: string, dKey: string): Row[] => {
    const out: Row[] = [];
    const list = s.redisKeys[schemasKey(cfg.id, db)];
    if (!list) return out;
    if (list.error) {
      out.push({ type: "status", key: `${dKey}:err`, depth: 2, text: list.error.message, tone: "error" });
    }
    if (list.keys.length === 0) {
      if (list.loading) out.push({ type: "status", key: `${dKey}:loading`, depth: 2, text: tr("layout.loading"), tone: "muted" });
      else if (!list.error && list.cursor === "0")
        out.push({ type: "status", key: `${dKey}:empty`, depth: 2, text: f ? tr("sidebar.noMatchingKeys") : tr("sidebar.noKeys"), tone: "muted" });
    }
    const sep = cfg.keySeparator || ":";
    const walk = (folder: KeyFolder, depth: number) => {
      for (const sub of folder.folders) {
        const fKey = nodeKey.folder(cfg.id, db, sub.prefix);
        const open = s.expanded[fKey] ?? !!f;
        out.push({ type: "folder", key: fKey, depth, connId: cfg.id, db, prefix: sub.prefix, name: sub.name, count: sub.count, open });
        if (open) walk(sub, depth + 1);
      }
      for (const { key: item, label } of folder.keys.slice(0, MAX_FOLDER_KEYS)) {
        out.push({ type: "key", key: nodeKey.key(cfg.id, db, item.key), depth, connId: cfg.id, db, item, label });
      }
      if (folder.keys.length > MAX_FOLDER_KEYS) {
        out.push({
          type: "status",
          key: `${nodeKey.folder(cfg.id, db, folder.prefix)}:cap`,
          depth,
          text: tr("sidebar.moreKeysNotListedFilter", { moreCount: formatCount(folder.keys.length - MAX_FOLDER_KEYS) }),
          tone: "muted",
        });
      }
    };
    walk(keyTree(list.keys, sep), 2);
    if (list.cursor !== "0" && list.keys.length > 0) {
      out.push({ type: "more", key: `${dKey}:more`, depth: 2, connId: cfg.id, db, loaded: list.keys.length, loading: list.loading });
    }
    return out;
  };

  for (const cfg of s.configs) {
    const cKey = nodeKey.conn(cfg.id);
    const cOpen = !!s.expanded[cKey];
    const st = s.status[cfg.id];
    const sub: Row[] = [];
    // Same words as the connection dialog's test while a Neon compute wakes (1.11.0).
    if (st?.state === "connecting" && !f && wakesOnConnect(cfg.kind, cfg.host)) {
      sub.push({ type: "status", key: `${cKey}:waking`, depth: 1, text: tr("project.neonWaking"), tone: "muted" });
    }
    if (st?.state === "error" && st.error && !f) {
      const error = st.error;
      sub.push({
        type: "status",
        key: `${cKey}:err`,
        depth: 1,
        text: error.message,
        tone: "error",
        // The host key warning card can be closed; bring it back from here.
        action: isHostKeyChanged(error)
          ? { label: tr("sidebar.viewDetails"), run: () => useUi.getState().setHostKeyAlert({ connId: cfg.id, error }) }
          : // What happened and what to do, in plain words (1.11.0).
            { label: tr("project.whatToDo"), run: () => useUi.getState().openDiagnosis(cfg.id, error) },
      });
    }
    const dbs = s.databases[cfg.id] ? visibleDatabases(s, cfg) : undefined;
    if (dbs && cOpen && !f && dbs.length === 0) {
      sub.push({ type: "status", key: `${cKey}:nodb`, depth: 1, text: tr("sidebar.noDatabasesShow"), tone: "muted" });
    }
    if (dbs && (cOpen || f)) {
      for (const db of dbs) {
        const dKey = nodeKey.db(cfg.id, db);
        const dOpen = !!s.expanded[dKey];
        if (cfg.kind === "redis") {
          const count = s.redisDbs[cfg.id]?.find((d) => d.index === dbIndex(db))?.keys;
          const list = s.redisKeys[schemasKey(cfg.id, db)];
          // With a filter only databases that were opened (and so scanned with MATCH) show up.
          if (f && (!list || (list.keys.length === 0 && !list.loading))) continue;
          const open = dOpen || (!!f && !!list);
          sub.push({ type: "db", key: dKey, depth: 1, connId: cfg.id, db, open, count, redis: true });
          if (open) sub.push(...keyRows(cfg, db, dKey));
          continue;
        }
        const schemas = s.schemas[schemasKey(cfg.id, db)];
        const inner: Row[] = [];
        if (dOpen || f) {
          if (schemas === undefined) {
            if (s.loading[dKey] && !f) inner.push({ type: "status", key: `${dKey}:loading`, depth: 2, text: tr("layout.loading"), tone: "muted" });
            const err = s.nodeErrors[dKey];
            if (err && !f) inner.push({ type: "status", key: `${dKey}:err`, depth: 2, text: err.message, tone: "error" });
          } else if (schemas.length === 0) {
            inner.push(...tableRows(cfg.id, db, null, 2, dKey));
          } else {
            for (const schema of schemas) {
              const sKey = nodeKey.schema(cfg.id, db, schema);
              const sOpen = !!s.expanded[sKey];
              const tables = sOpen || f ? tableRows(cfg.id, db, schema, 3, sKey) : [];
              if (f && tables.length === 0) continue;
              inner.push({ type: "schema", key: sKey, depth: 2, connId: cfg.id, db, schema, open: sOpen || !!f });
              inner.push(...tables);
            }
          }
        }
        if (f && inner.length === 0) continue;
        sub.push({ type: "db", key: dKey, depth: 1, connId: cfg.id, db, open: dOpen || !!f });
        sub.push(...inner);
      }
    }
    if (f) {
      if (sub.length === 0 && !cfg.name.toLowerCase().includes(f)) continue;
      rows.push({ type: "conn", key: cKey, depth: 0, cfg, open: sub.length > 0 });
      rows.push(...sub);
    } else {
      rows.push({ type: "conn", key: cKey, depth: 0, cfg, open: cOpen });
      if (cOpen || st?.state === "error") rows.push(...sub);
    }
  }
  return rows;
}

export function ConnectionTree() {
  const state = useConnections();
  const rows = useMemo(() => buildRows(state, state.filter), [state]);
  const simpleMode = useNovice((s) => s.mode === "simple");
  const [menuRow, setMenuRow] = useState<Row | null>(null);
  const listRef = useRef<HTMLDivElement>(null);

  // Keep the highlighted row in step with the active data tab (switching tabs, ⌘K jumps).
  const activeTableKey = useTabs((s) => {
    const tab = s.tabs.find((t) => t.id === s.activeId);
    if (tab?.kind === "table" || (tab?.kind === "design" && tab.table.name)) return nodeKey.table(tab.connId, tab.table);
    if (tab?.kind === "collection")
      return nodeKey.table(tab.connId, { database: tab.database, schema: null, name: tab.collection });
    if (tab?.kind === "redisKey" && !tab.keyNotKept) return nodeKey.key(tab.connId, `db${tab.db}`, tab.key);
    return null;
  });
  useEffect(() => {
    if (activeTableKey) useConnections.getState().setSelected(activeTableKey);
  }, [activeTableKey]);

  const activate = (row: Row, viaKeyboard = false) => {
    const c = useConnections.getState();
    switch (row.type) {
      case "conn":
        if (row.open) c.toggle(row.key, false);
        else void c.expandConnection(row.cfg.id);
        break;
      case "db":
        if (row.open) c.toggle(row.key, false);
        else void c.expandDatabase(row.connId, row.db);
        break;
      case "schema":
        if (row.open) c.toggle(row.key, false);
        else void c.expandSchema(row.connId, row.db, row.schema);
        break;
      case "table":
        if (viaKeyboard) useTabs.getState().openTable(row.connId, row.table);
        break;
      case "folder":
        c.toggle(row.key, !row.open);
        break;
      case "key":
        if (viaKeyboard) useTabs.getState().openRedisKey(row.connId, dbIndex(row.db), row.item.key);
        break;
      case "more":
        void c.scanKeys(row.connId, row.db, true);
        break;
      case "status":
        row.retry?.();
        break;
    }
  };

  const onKeyDown = (e: React.KeyboardEvent) => {
    const idx = rows.findIndex((r) => r.key === state.selected);
    const select = (i: number) => {
      const r = rows[Math.max(0, Math.min(rows.length - 1, i))];
      if (!r) return;
      state.setSelected(r.key);
      listRef.current?.querySelector(`[data-key="${CSS.escape(r.key)}"]`)?.scrollIntoView({ block: "nearest" });
    };
    const row = rows[idx];
    switch (e.key) {
      case "ArrowDown":
        e.preventDefault();
        select(idx + 1);
        break;
      case "ArrowUp":
        e.preventDefault();
        select(idx - 1);
        break;
      case "ArrowRight":
        e.preventDefault();
        if (row && "open" in row && !row.open) activate(row);
        else select(idx + 1);
        break;
      case "ArrowLeft":
        e.preventDefault();
        if (row && "open" in row && row.open) activate(row);
        else if (row) {
          for (let i = idx - 1; i >= 0; i--) if (rows[i].depth < row.depth) return select(i);
        }
        break;
      case "Enter":
        e.preventDefault();
        if (row) activate(row, true);
        break;
    }
  };

  return (
    <ContextMenu onOpenChange={(open) => !open && setMenuRow(null)}>
      {/* Rows record themselves in onContextMenu (bubbles before the trigger opens). */}
      <ContextMenuTrigger asChild>
        <div
          ref={listRef}
          tabIndex={0}
          onKeyDown={onKeyDown}
          onContextMenu={(e) => {
            if (e.target === e.currentTarget) setMenuRow(null);
          }}
          className="min-h-0 flex-1 overflow-y-auto px-1.5 pb-2 outline-none"
          role="tree"
        >
          {rows.map((r) => (
            <TreeRow
              key={r.key}
              row={r}
              selected={state.selected === r.key}
              filter={state.filter}
              onActivate={activate}
              onMenu={setMenuRow}
            />
          ))}
          {state.loaded && state.configs.length === 0 && (
            <div className="px-3 py-6 text-center text-xs leading-relaxed text-muted-foreground">
              {tr("sidebar.noConnectionsYet")}<br />
              <button className="mt-1 text-primary hover:underline" onClick={() => useUi.getState().openNewConnection()}>
                {tr("sidebar.newConnection")}</button>
              <br />
              <button className="text-primary hover:underline" onClick={() => runCommand("import_connections")}>
                {tr("sidebar.importConnectionsAnotherMac")}</button>
            </div>
          )}
          {state.filter && rows.length === 0 && state.configs.length > 0 && (
            <div className="px-3 py-6 text-center text-xs text-muted-foreground">
              {tr("sidebar.nothingLoadedMatches", { filter: state.filter })}</div>
          )}
        </div>
      </ContextMenuTrigger>
      {menuRow ? simpleMode ? <SimpleRowMenu row={menuRow} /> : <RowMenu row={menuRow} /> : <BlankMenu />}
    </ContextMenu>
  );
}

const TreeRow = memo(function TreeRow({
  row,
  selected,
  filter,
  onActivate,
  onMenu,
}: {
  row: Row;
  selected: boolean;
  filter: string;
  onActivate: (r: Row) => void;
  onMenu: (r: Row) => void;
}) {
  const setSelected = useConnections((s) => s.setSelected);
  const status = useConnections((s) => (row.type === "conn" ? s.status[row.cfg.id] : undefined));
  const missing = useConnections((s) => (row.type === "conn" ? s.missingFiles[row.cfg.id] : undefined));
  const expandable = row.type === "conn" || row.type === "db" || row.type === "schema" || row.type === "folder";
  const open = "open" in row && row.open;
  // Tables: the first lines of their notes on hover (the database's short notes load on the
  // first hover; the native tooltip shows after they are in).
  const note = useNotes((s) =>
    row.type === "table" ? s.briefs[`${row.connId}\u0000${row.table.database}`]?.table(row.table.schema ?? null, row.table.name)?.text : undefined,
  );

  const label = (() => {
    switch (row.type) {
      case "conn":
        return row.cfg.name;
      case "db":
        return row.db;
      case "schema":
        return row.schema;
      case "table":
        return row.table.name;
      case "folder":
        return row.name || tr("sidebar.empty");
      case "key":
        return row.label || tr("sidebar.empty");
      case "more":
        return "";
      case "status":
        return row.text;
    }
  })();

  if (row.type === "more") {
    return (
      <div
        data-key={row.key}
        className="flex h-[22px] items-center gap-1.5 pr-2 text-xs text-muted-foreground"
        style={{ paddingLeft: 8 + row.depth * 14 + 16 }}
      >
        <span className="tabular-nums">{tr("sidebar.loaded", { loaded: formatCount(row.loaded) })}</span>
        <span>·</span>
        {row.loading ? (
          <span className="flex items-center gap-1">
            <Loader2 className="size-3 animate-spin" /> {tr("sidebar.loading")}</span>
        ) : (
          <button className="text-primary hover:underline" onClick={() => onActivate(row)}>
            {tr("sidebar.loadMore")}</button>
        )}
      </div>
    );
  }

  if (row.type === "status") {
    const busy = row.key.endsWith(":loading");
    return (
      <div
        className={cn(
          "flex h-[22px] items-center gap-1.5 truncate pr-2 text-xs",
          row.tone === "error" ? "text-destructive" : "text-muted-foreground",
        )}
        style={{ paddingLeft: 8 + row.depth * 14 + 16 }}
        title={row.text}
      >
        {row.tone === "error" ? (
          <AlertCircle className="size-3 shrink-0" />
        ) : busy ? (
          <Loader2 className="size-3 shrink-0 animate-spin" />
        ) : null}
        <span className="truncate">{row.text}</span>
        {row.action && (
          <button
            className="ml-auto shrink-0 rounded px-1 text-primary hover:bg-hover"
            onClick={row.action.run}
          >
            {row.action.label}
          </button>
        )}
      </div>
    );
  }

  return (
    <div
      data-key={row.key}
      role="treeitem"
      aria-expanded={expandable ? open : undefined}
      aria-selected={selected}
      className={cn(
        "flex h-[22px] items-center gap-1.5 rounded-[5px] pr-1.5 text-[13px]",
        selected ? "bg-selection" : "hover:bg-hover",
      )}
      style={{ paddingLeft: 4 + row.depth * 14 }}
      onMouseDown={(e) => {
        if (e.button === 0 || e.button === 2) setSelected(row.key);
      }}
      onClick={(e) => {
        if (e.detail === 1 && expandable && (e.target as HTMLElement).closest("[data-chevron]")) onActivate(row);
      }}
      onDoubleClick={() => {
        if (row.type === "table") useTabs.getState().openTable(row.connId, row.table);
        else if (row.type === "key") useTabs.getState().openRedisKey(row.connId, dbIndex(row.db), row.item.key);
        else onActivate(row);
      }}
      onContextMenu={() => onMenu(row)}
    >
      <span data-chevron className="flex size-4 shrink-0 items-center justify-center text-muted-foreground">
        {expandable && <ChevronRight className={cn("size-3 transition-transform duration-100", open && "rotate-90")} />}
      </span>
      <RowIcon row={row} />
      <span
        className={cn(
          "min-w-0 truncate",
          row.type === "conn" && "font-medium",
          row.type === "db" && row.redis && row.count === 0 && "text-faint-foreground",
          row.type === "key" && typeof row.item.key !== "string" && "font-mono text-[11.5px]",
        )}
        title={
          row.type === "key"
            ? bytesText(row.item.key) + (row.item.slot != null ? `\nslot ${row.item.slot} · ${row.item.node ?? "?"}` : "")
            : row.type === "table" && note
              ? `${row.table.name}\n${firstLines(note, 2, 160)}`
              : undefined
        }
        onMouseEnter={row.type === "table" ? () => void useNotes.getState().brief(row.connId, row.table.database) : undefined}
      >
        <Highlight
          text={label}
          query={row.type === "table" || (row.type === "key" && !/[*?[]/.test(filter)) ? filter : ""}
        />
      </span>
      {row.type === "conn" && <ConnBadges cfg={row.cfg} state={status?.state} missing={missing} />}
      {row.type === "db" && row.count !== undefined && (
        <span className="ml-auto pl-1 text-[11px] text-faint-foreground tabular-nums">{formatCount(row.count)}</span>
      )}
      {row.type === "key" && row.item.slot != null && (
        <span
          className="ml-auto pl-1 font-mono text-[10.5px] text-faint-foreground tabular-nums"
          title={tr("sidebar.slot", { slot: row.item.slot, node: row.item.node ?? "?" })}
        >
          {row.item.node ? `${row.item.slot} · ${shortNode(row.item.node)}` : row.item.slot}
        </span>
      )}
      {row.type === "folder" && (
        <span className="ml-auto pl-1 text-[11px] text-faint-foreground tabular-nums">{formatCount(row.count)}</span>
      )}
      {row.type === "table" && row.info.count != null && (
        <span className="ml-auto pl-1 text-[11px] text-faint-foreground tabular-nums">{formatCount(row.info.count)}</span>
      )}
    </div>
  );
});

/** The port tells nodes apart in the narrow tree; the tooltip has the whole address. */
function shortNode(addr: string): string {
  const i = addr.lastIndexOf(":");
  return i > 0 ? addr.slice(i) : addr;
}

function RowIcon({ row }: { row: Row }) {
  switch (row.type) {
    case "conn": {
      const hex = labelHex(row.cfg.color);
      return (
        <span className="relative flex shrink-0">
          <DbIcon kind={row.cfg.kind} />
          {hex && (
            <span
              className="absolute -right-0.5 -bottom-0.5 size-[7px] rounded-full ring-[1.5px] ring-sidebar"
              style={{ background: hex }}
            />
          )}
        </span>
      );
    }
    case "db":
      return <Database className="size-3.5 shrink-0 text-muted-foreground" strokeWidth={1.75} />;
    case "schema":
      return <FolderClosed className="size-3.5 shrink-0 text-muted-foreground" strokeWidth={1.75} />;
    case "table": {
      const Icon =
        row.info.kind === "view"
          ? Eye
          : row.info.kind === "collection"
            ? Braces
            : row.info.kind === "timeseries"
              ? Clock
              : Table2;
      return <Icon className="size-3.5 shrink-0 text-muted-foreground" strokeWidth={1.75} />;
    }
    case "folder": {
      const Icon = row.open ? FolderOpen : FolderClosed;
      return <Icon className="size-3.5 shrink-0 text-muted-foreground" strokeWidth={1.75} />;
    }
    case "key": {
      const t = typeInfo(row.item.keyType);
      return (
        <span
          className="w-[38px] shrink-0 rounded-[3px] text-center text-[9px] leading-[14px] font-semibold tracking-wide"
          style={{ color: t.color, background: `${t.color}1c` }}
          title={t.label}
        >
          {t.short}
        </span>
      );
    }
    default:
      return null;
  }
}

/** Small SSH icon: the connection goes through a tunnel. Hover shows the chain; colored by state. */
export function SshBadge({ cfg, className }: { cfg: ConnectionConfig; className?: string }) {
  const tunnel = useConnections((s) => s.tunnels[cfg.id]);
  const chain = sshChainText(cfg);
  if (!chain) return null;
  const state = tunnel?.state;
  const title =
    state === "down"
      ? tr("sidebar.sshTunnelDownReconnectingFailed", { message: tunnel?.message ?? "", chain: tunnel?.chain ?? chain })
      : state === "reconnecting"
        ? tr("sidebar.reconnectingSSHTunnel", { chain: tunnel?.chain ?? chain })
        : tr("sidebar.throughSSHTunnelMac", { chain, localPort: tunnel ? tr("layout.localPort", { localPort: tunnel.localPort }) : "" });
  return (
    <span
      title={title}
      className={cn(
        "flex shrink-0 items-center",
        state === "down" ? "text-destructive" : state === "reconnecting" ? "text-warning" : "text-muted-foreground",
        className,
      )}
    >
      {state === "reconnecting" ? <Loader2 className="size-3 animate-spin" /> : <Waypoints className="size-3" strokeWidth={2} />}
    </span>
  );
}

/** Files the connection needs that are not on this Mac (after an import): click to pick them again. */
function MissingBadge({ cfg, missing }: { cfg: ConnectionConfig; missing: MissingFile[] }) {
  const lines = missing.map((m) => tr("sidebar.whatColonDisplay", { what: m.what, display: m.display }));
  return (
    <button
      type="button"
      title={tr("sidebar.notFoundMacClickEdit", { lines: lines.join("\n") })}
      aria-label={tr("sidebar.missingFiles")}
      className="flex shrink-0 items-center rounded-[3px] text-warning hover:bg-hover"
      onClick={(e) => {
        e.stopPropagation();
        useUi.getState().openEditConnection(cfg.id, missing[0].tab);
      }}
      onDoubleClick={(e) => e.stopPropagation()}
    >
      <AlertTriangle className="size-3" />
    </button>
  );
}

function ConnBadges({ cfg, state, missing }: { cfg: ConnectionConfig; state?: string; missing?: MissingFile[] }) {
  return (
    <span className="ml-auto flex shrink-0 items-center gap-1 pl-1">
      {missing && missing.length > 0 && <MissingBadge cfg={cfg} missing={missing} />}
      <SshBadge cfg={cfg} />
      {cfg.environment === "prod" && (
        <span className="rounded-[3px] bg-prod px-1 text-[9.5px] leading-[14px] font-semibold text-white">PROD</span>
      )}
      {cfg.environment === "test" && (
        <span className="rounded-[3px] border border-warning/60 px-1 text-[9.5px] leading-[12px] font-semibold text-warning">
          TEST
        </span>
      )}
      {state === "connecting" && <Loader2 className="size-3 animate-spin text-muted-foreground" />}
      {state === "connected" && <span className="size-1.5 rounded-full bg-success" title={tr("sidebar.connected")} />}
      {state === "error" && <AlertCircle className="size-3 text-destructive" />}
    </span>
  );
}

function Highlight({ text, query }: { text: string; query: string }) {
  const q = query.trim().toLowerCase();
  const i = q ? text.toLowerCase().indexOf(q) : -1;
  if (i < 0) return <>{text}</>;
  return (
    <>
      {text.slice(0, i)}
      <mark className="rounded-[2px] bg-yellow-300/60 text-inherit dark:bg-yellow-500/40">{text.slice(i, i + q.length)}</mark>
      {text.slice(i + q.length)}
    </>
  );
}

function BlankMenu() {
  return (
    <ContextMenuContent>
      <ContextMenuItem onSelect={() => useUi.getState().openNewConnection()}>
        <Plug />
        {tr("sidebar.newConnection")}</ContextMenuItem>
      <ContextMenuSeparator />
      <ContextMenuItem onSelect={() => runCommand("import_connections")}>
        <FileInput />
        {tr("sidebar.importConnections")}</ContextMenuItem>
      <ContextMenuItem
        disabled={useConnections.getState().configs.length === 0}
        onSelect={() => runCommand("export_connections")}
      >
        <FileOutput />
        {tr("sidebar.exportConnections")}</ContextMenuItem>
    </ContextMenuContent>
  );
}

/** 生成测试数据…: greyed out with the reason on production connections (the backend refuses too). */
function DatagenItem({ target }: { target: DatagenTarget }) {
  const reason = datagenBlocked(useConnections.getState().getConfig(target.connId));
  return (
    <ContextMenuItem disabled={!!reason} onSelect={() => useTransfers.getState().openDatagen(target)}>
      <Sparkles />
      {tr("sidebar.generateTestData")}{reason && <span className="ml-auto pl-4 text-[11px]">{reason}</span>}
    </ContextMenuItem>
  );
}

/** 新手界面 (1.15.0): simple mode's short menus; 「更多 ▸」 holds the full interface's menu for
 *  the same row (the same component, so nothing has a path of its own). */
function SimpleRowMenu({ row }: { row: Row }) {
  const c = useConnections.getState();
  const tabs = useTabs.getState();
  const more = (
    <>
      <ContextMenuSeparator />
      <ContextMenuSub>
        <ContextMenuSubTrigger>
          <LayoutGrid />
          {tr("novice.moreMenu")}
        </ContextMenuSubTrigger>
        <ContextMenuSubContent>
          <RowMenu row={row} Shell={Fragment} />
        </ContextMenuSubContent>
      </ContextMenuSub>
    </>
  );
  if (row.type === "conn") {
    const cfg = row.cfg;
    const connected = c.status[cfg.id]?.state === "connected";
    return (
      <ContextMenuContent>
        {cfg.kind !== "redis" && (
          <ContextMenuItem onSelect={() => tabs.openQa(cfg.id)}>
            <MessagesSquare />
            {tr("qa.menuItem")}
          </ContextMenuItem>
        )}
        <ContextMenuItem onSelect={() => openFindInDatabase({ connId: cfg.id, database: c.defaultDatabase(cfg.id), schema: null })}>
          <SearchCode />
          {tr("find.menuItem")}
        </ContextMenuItem>
        <ContextMenuItem onSelect={() => tabs.openHealth(cfg.id)}>
          <Stethoscope />
          {tr("health.menuItem")}
        </ContextMenuItem>
        <ContextMenuItem onSelect={() => tabs.openBackup(cfg.id)}>
          <ArchiveRestore />
          {tr("backup.menuItem")}
        </ContextMenuItem>
        <ContextMenuItem onSelect={() => openDbNotes(cfg.id)}>
          <NotebookText />
          {tr("sidebar.databaseNotes")}
        </ContextMenuItem>
        <ContextMenuSeparator />
        <ContextMenuItem onSelect={() => useUi.getState().openEditConnection(cfg.id)}>
          <Pencil />
          {tr("sidebar.editConnection")}
        </ContextMenuItem>
        {connected ? (
          <ContextMenuItem onSelect={() => void c.disconnect(cfg.id)}>
            <Unplug />
            {tr("sidebar.disconnect")}
          </ContextMenuItem>
        ) : (
          <ContextMenuItem onSelect={() => void c.expandConnection(cfg.id)}>
            <Plug />
            {tr("sidebar.connect")}
          </ContextMenuItem>
        )}
        <ContextMenuItem destructive onSelect={() => void deleteConnection(cfg)}>
          <Trash2 />
          {tr("sidebar.deleteConnectionMenu")}
        </ContextMenuItem>
        {more}
      </ContextMenuContent>
    );
  }
  if (row.type === "table") {
    const mongo = c.getConfig(row.connId)?.kind === "mongodb";
    return (
      <ContextMenuContent>
        <ContextMenuItem onSelect={() => tabs.openTable(row.connId, row.table)}>
          {mongo ? <Braces /> : <Table2 />}
          {tr("novice.viewData")}
        </ContextMenuItem>
        <ContextMenuItem
          onSelect={() =>
            mongo
              ? tabs.openNotes(row.connId, row.table.database, null, { schema: null, name: row.table.name, kind: "collection" })
              : tabs.openTable(row.connId, row.table, { view: "notes" })
          }
        >
          <NotebookText />
          {tr("sidebar.notes")}
        </ContextMenuItem>
        {!(mongo && row.info.kind === "view") && (
          <ContextMenuItem onSelect={() => tabs.openBackup(row.connId, mongo ? { schema: row.table.database, name: row.table.name } : { database: row.table.database, schema: row.table.schema ?? null, name: row.table.name })}>
            <ArchiveRestore />
            {tr("backup.menuItem")}
          </ContextMenuItem>
        )}
        {more}
      </ContextMenuContent>
    );
  }
  if (row.type === "db" || row.type === "schema") {
    const db = row.type === "db" && row.redis ? String(dbIndex(row.db)) : row.db;
    return (
      <ContextMenuContent>
        <ContextMenuItem onSelect={() => openFindInDatabase({ connId: row.connId, database: row.db, schema: row.type === "schema" ? row.schema : null })}>
          <SearchCode />
          {tr("find.menuItem")}
        </ContextMenuItem>
        <ContextMenuItem onSelect={() => tabs.openNotes(row.connId, db)}>
          <NotebookText />
          {tr("sidebar.databaseNotes")}
        </ContextMenuItem>
        <ContextMenuItem onSelect={() => void c.refresh(row.connId, row.db, row.type === "schema" ? row.schema : undefined)}>
          <RefreshCw />
          {tr("sidebar.refresh")}
        </ContextMenuItem>
        {more}
      </ContextMenuContent>
    );
  }
  return <RowMenu row={row} />;
}

function RowMenu({ row, Shell = ContextMenuContent }: { row: Row; Shell?: React.ElementType }) {
  const c = useConnections.getState();
  const tabs = useTabs.getState();
  const xfer = useTransfers.getState();
  const copy = (s: string) => void writeText(s).catch(() => navigator.clipboard?.writeText(s));

  if (row.type === "status" || row.type === "more") return <BlankMenu />;

  if (row.type === "key") {
    const key = row.item.key;
    return (
      <Shell>
        <ContextMenuItem onSelect={() => tabs.openRedisKey(row.connId, dbIndex(row.db), key)}>
          <KeyRound />
          {tr("sidebar.open")}</ContextMenuItem>
        <ContextMenuItem onSelect={() => copy(bytesText(key))}>
          <Copy />
          {tr("sidebar.copyKey")}</ContextMenuItem>
        <ContextMenuItem
          shortcut={SHORTCUT_LABELS.export}
          onSelect={() => xfer.openRedisExport({ connId: row.connId, db: dbIndex(row.db), keys: [key], pattern: null })}
        >
          <Download />
          {tr("sidebar.exportKeys")}</ContextMenuItem>
        <ContextMenuSeparator />
        <ContextMenuItem destructive onSelect={() => void deleteKey(row.connId, dbIndex(row.db), key)}>
          <Trash2 />
          {tr("sidebar.deleteKey")}</ContextMenuItem>
      </Shell>
    );
  }

  if (row.type === "folder") {
    return (
      <Shell>
        <ContextMenuItem onSelect={() => copy(row.prefix)}>
          <Copy />
          {tr("sidebar.copyPrefix")}</ContextMenuItem>
        <ContextMenuItem onSelect={() => useConnections.getState().setFilter(`${row.prefix}*`)}>
          <FolderOpen />
          {tr("sidebar.showOnlyGroup", { prefix: row.prefix })}</ContextMenuItem>
        <ContextMenuItem
          onSelect={() =>
            xfer.openRedisExport({ connId: row.connId, db: dbIndex(row.db), keys: [], pattern: `${escapeGlob(row.prefix)}*` })
          }
        >
          <Download />
          {tr("sidebar.exportGroup")}</ContextMenuItem>
        <ContextMenuItem onSelect={() => void c.refresh(row.connId, row.db)}>
          <RefreshCw />
          {tr("sidebar.refresh")}</ContextMenuItem>
      </Shell>
    );
  }

  if (row.type === "table") {
    const cfg = c.getConfig(row.connId);
    if (cfg?.kind === "mongodb") {
      return (
        <Shell>
          <ContextMenuItem onSelect={() => tabs.openTable(row.connId, row.table)}>
            <Braces />
            {row.info.kind === "view" ? tr("sidebar.openView") : tr("sidebar.openCollection")}
          </ContextMenuItem>
          <ContextMenuItem
            onSelect={() =>
              tabs.newQuery({ connId: row.connId, database: row.table.database, sql: mongoFindText(row.table.name) })
            }
          >
            <SquareTerminal />
            {tr("sidebar.newQuery")}</ContextMenuItem>
          <ContextMenuItem
            onSelect={() => tabs.openNotes(row.connId, row.table.database, null, { schema: null, name: row.table.name, kind: "collection" })}
          >
            <NotebookText />
            {tr("sidebar.notes")}</ContextMenuItem>
          {row.info.kind !== "view" && (
            <ContextMenuItem onSelect={() => tabs.openBackup(row.connId, { schema: row.table.database, name: row.table.name })}>
              <ArchiveRestore />
              {tr("backup.menuItem")}</ContextMenuItem>
          )}
          <ContextMenuSeparator />
          <ContextMenuItem
            onSelect={() =>
              xfer.openExport({ kind: "collection", connId: row.connId, database: row.table.database, collection: row.table.name })
            }
          >
            <Download />
            {tr("sidebar.export")}</ContextMenuItem>
          {row.info.kind !== "view" && (
            <ContextMenuItem
              onSelect={() =>
                xfer.openImport({ connId: row.connId, database: row.table.database, schema: null, table: row.table.name })
              }
            >
              <Upload />
              {tr("sidebar.importData")}</ContextMenuItem>
          )}
          {row.info.kind !== "view" && (
            <DatagenItem target={{ kind: "mongo", connId: row.connId, database: row.table.database, collection: row.table.name }} />
          )}
          <ContextMenuSeparator />
          <ContextMenuItem onSelect={() => copy(row.table.name)}>
            <Copy />
            {tr("sidebar.copyName")}</ContextMenuItem>
          <ContextMenuItem onSelect={() => void c.refresh(row.connId, row.table.database, null)}>
            <RefreshCw />
            {tr("sidebar.refresh")}</ContextMenuItem>
        </Shell>
      );
    }
    // The designer and the table operations: MySQL, PostgreSQL and SQLite tables (not views).
    const designable = isDesignable(cfg?.kind) && row.info.kind === "table";
    return (
      <Shell>
        <ContextMenuItem onSelect={() => tabs.openTable(row.connId, row.table)}>
          <Table2 />
          {tr("sidebar.openTable")}</ContextMenuItem>
        <ContextMenuItem onSelect={() => tabs.openTable(row.connId, row.table, { view: "notes" })}>
          <NotebookText />
          {tr("sidebar.notes")}</ContextMenuItem>
        {designable && (
          <ContextMenuItem shortcut={SHORTCUT_LABELS.design_table} onSelect={() => tabs.openDesign(row.connId, row.table)}>
            <PencilRuler />
            {tr("sidebar.designTable")}</ContextMenuItem>
        )}
        {designable && (
          <ContextMenuItem
            shortcut={SHORTCUT_LABELS.er_diagram}
            onSelect={() => tabs.openEr(row.connId, row.table.database, row.table.schema ?? null, row.table)}
          >
            <Network />
            {tr("sidebar.erDiagramCenteredTable")}</ContextMenuItem>
        )}
        {designable && (
          <ContextMenuItem
            onSelect={() =>
              tabs.openDataDiff(
                {
                  source: { connId: row.connId, database: row.table.database, schema: cfg?.kind === "postgres" ? (row.table.schema ?? "public") : null },
                  tables: [row.table.name],
                },
                true,
              )
            }
          >
            <Diff />
            {tr("sidebar.compareData")}</ContextMenuItem>
        )}
        <ContextMenuItem
          onSelect={() =>
            tabs.newQuery({
              connId: row.connId,
              database: row.table.database,
              sql: selectStarSql(cfg?.kind ?? "sqlite", row.table),
            })
          }
        >
          <SquareTerminal />
          {tr("sidebar.newQuery")}</ContextMenuItem>
        <ContextMenuSeparator />
        <ContextMenuItem
          onSelect={() => xfer.openExport({ kind: "table", connId: row.connId, table: row.table, filter: "", sort: null })}
        >
          <Download />
          {tr("sidebar.export")}</ContextMenuItem>
        {row.info.kind === "table" && (
          <ContextMenuItem
            onSelect={() =>
              xfer.openImport({
                connId: row.connId,
                database: row.table.database,
                schema: row.table.schema ?? null,
                table: row.table.name,
              })
            }
          >
            <Upload />
            {tr("sidebar.importData")}</ContextMenuItem>
        )}
        {designable && (
          <DatagenItem
            target={{
              kind: "sql",
              connId: row.connId,
              database: row.table.database,
              schema: cfg?.kind === "postgres" ? (row.table.schema ?? "public") : null,
              tables: [row.table.name],
            }}
          />
        )}
        <ContextMenuSeparator />
        <ContextMenuItem onSelect={() => copy(row.table.name)}>
          <Copy />
          {tr("sidebar.copyName")}</ContextMenuItem>
        <ContextMenuItem onSelect={() => void c.refresh(row.connId, row.table.database, row.table.schema ?? null)}>
          <RefreshCw />
          {tr("sidebar.refresh")}</ContextMenuItem>
        <ContextMenuItem onSelect={() => tabs.openBackup(row.connId, { database: row.table.database, schema: row.table.schema ?? null, name: row.table.name })}>
          <ArchiveRestore />
          {tr("backup.menuItem")}</ContextMenuItem>
        {designable && (
          <>
            <ContextMenuSeparator />
            <ContextMenuItem onSelect={() => tableOp(row.connId, row.table, "rename")}>
              <Pencil />
              {tr("sidebar.rename")}</ContextMenuItem>
            <ContextMenuItem onSelect={() => tableOp(row.connId, row.table, "copy")}>
              <CopyPlus />
              {tr("sidebar.duplicateTableStructureOnly")}</ContextMenuItem>
            <ContextMenuItem onSelect={() => tableOp(row.connId, row.table, "copyData")}>
              <CopyPlus />
              {tr("sidebar.duplicateTableStructureData")}</ContextMenuItem>
            <ContextMenuItem destructive onSelect={() => tableOp(row.connId, row.table, "truncate")}>
              <Eraser />
              {tr("sidebar.emptyTable")}</ContextMenuItem>
            <ContextMenuItem destructive onSelect={() => tableOp(row.connId, row.table, "drop")}>
              <Trash2 />
              {tr("sidebar.deleteTable")}</ContextMenuItem>
          </>
        )}
      </Shell>
    );
  }

  if (row.type === "db" && row.redis) {
    return (
      <Shell>
        <ContextMenuItem onSelect={() => tabs.openRedisConsole(row.connId, dbIndex(row.db))}>
          <Terminal />
          {tr("sidebar.newConsole")}</ContextMenuItem>
        <ContextMenuItem onSelect={() => useUi.getState().setNewKey({ connId: row.connId, db: dbIndex(row.db), from: placeNow(row.connId) })}>
          <Plus />
          {tr("sidebar.newKey")}</ContextMenuItem>
        <ContextMenuItem onSelect={() => openFindInDatabase({ connId: row.connId, database: row.db, schema: null })}>
          <SearchCode />
          {tr("find.menuItem")}</ContextMenuItem>
        <ContextMenuItem shortcut={SHORTCUT_LABELS.db_notes} onSelect={() => tabs.openNotes(row.connId, String(dbIndex(row.db)))}>
          <NotebookText />
          {tr("sidebar.databaseNotes")}</ContextMenuItem>
        <ContextMenuItem onSelect={() => void c.refresh(row.connId, row.db)}>
          <RefreshCw />
          {tr("sidebar.refresh")}</ContextMenuItem>
        <ContextMenuSeparator />
        <ContextMenuItem
          shortcut={SHORTCUT_LABELS.export}
          onSelect={() =>
            xfer.openRedisExport({ connId: row.connId, db: dbIndex(row.db), keys: [], pattern: c.filter.trim() || null })
          }
        >
          <Download />
          {tr("sidebar.exportKeys")}</ContextMenuItem>
        <ContextMenuItem
          shortcut={SHORTCUT_LABELS.import_data}
          onSelect={() => xfer.openRedisImport({ connId: row.connId, db: dbIndex(row.db) })}
        >
          <Upload />
          {tr("sidebar.importKeys")}</ContextMenuItem>
        <DatagenItem target={{ kind: "redis", connId: row.connId, db: dbIndex(row.db) }} />
        <ContextMenuSeparator />
        <ContextMenuItem onSelect={() => copy(row.db)}>
          <Copy />
          {tr("sidebar.copyName")}</ContextMenuItem>
      </Shell>
    );
  }

  if (row.type === "db" || row.type === "schema") {
    const kind = c.getConfig(row.connId)?.kind;
    const schema = row.type === "schema" ? row.schema : null;
    // PostgreSQL works per schema: tables, dumps and imports live on the schema rows.
    const tablesHere = kind === "mysql" || kind === "sqlite" || (kind === "postgres" && schema !== null);
    return (
      <Shell>
        <ContextMenuItem onSelect={() => tabs.newQuery({ connId: row.connId, database: row.db })}>
          <SquareTerminal />
          {tr("sidebar.newQuery")}</ContextMenuItem>
        <ContextMenuItem shortcut={SHORTCUT_LABELS.db_notes} onSelect={() => tabs.openNotes(row.connId, row.db)}>
          <NotebookText />
          {tr("sidebar.databaseNotes")}</ContextMenuItem>
        <ContextMenuItem onSelect={() => openFindInDatabase({ connId: row.connId, database: row.db, schema })}>
          <SearchCode />
          {tr("find.menuItem")}</ContextMenuItem>
        <ContextMenuItem
          onSelect={() => void c.refresh(row.connId, row.db, row.type === "schema" ? row.schema : undefined)}
        >
          <RefreshCw />
          {tr("sidebar.refresh")}</ContextMenuItem>
        {tablesHere && isDesignable(kind) && (
          <ContextMenuItem
            shortcut={SHORTCUT_LABELS.new_table}
            onSelect={() => tabs.openDesign(row.connId, { database: row.db, schema, name: "" }, true)}
          >
            <PencilRuler />
            {tr("sidebar.newTable")}</ContextMenuItem>
        )}
        {isDesignable(kind) && (
          <ContextMenuItem
            shortcut={SHORTCUT_LABELS.er_diagram}
            onSelect={() => tabs.openEr(row.connId, row.db, schema)}
          >
            <Network />
            {kind === "postgres" && schema === null ? tr("sidebar.erDiagramWholeDatabase") : tr("sidebar.erDiagram")}
          </ContextMenuItem>
        )}
        {isDesignable(kind) && (
          <ContextMenuItem
            onSelect={() =>
              tabs.openSchemaDiff({ connId: row.connId, database: row.db, schema: kind === "postgres" ? (schema ?? "public") : null }, true)
            }
          >
            <GitCompareArrows />
            {tr("sidebar.compareSchema")}</ContextMenuItem>
        )}
        {isDesignable(kind) && (
          <ContextMenuItem
            onSelect={() =>
              tabs.openDataDiff({ source: { connId: row.connId, database: row.db, schema: kind === "postgres" ? (schema ?? "public") : null } }, true)
            }
          >
            <Diff />
            {tr("sidebar.compareData")}</ContextMenuItem>
        )}
        {isDesignable(kind) && (
          <ContextMenuItem
            onSelect={() =>
              useUi.getState().openSnapshotSave({ connId: row.connId, database: row.db, schema: kind === "postgres" ? (schema ?? "public") : null }, true)
            }
          >
            <Camera />
            {tr("sidebar.saveSchemaSnapshot")}</ContextMenuItem>
        )}
        <ContextMenuSeparator />
        {tablesHere && (
          <>
            <ContextMenuItem onSelect={() => xfer.openExport({ kind: "tables", connId: row.connId, database: row.db, schema })}>
              <Download />
              {tr("sidebar.exportTables")}</ContextMenuItem>
            <ContextMenuItem onSelect={() => xfer.openDump({ connId: row.connId, database: row.db, schema })}>
              <DatabaseBackup />
              {schema ? tr("sidebar.dumpSchema") : tr("sidebar.dumpDatabase")}
            </ContextMenuItem>
          </>
        )}
        {(tablesHere || kind === "mongodb") && (
          <ContextMenuItem
            onSelect={() => xfer.openImport({ connId: row.connId, database: row.db, schema, table: null })}
          >
            <Upload />
            {tr("sidebar.importData")}</ContextMenuItem>
        )}
        {kind !== "mongodb" && (
          <ContextMenuItem
            onSelect={() => xfer.openSqlFile({ connId: row.connId, database: row.db })}
          >
            <FileInput />
            {tr("sidebar.runSQLFile")}</ContextMenuItem>
        )}
        {tablesHere && isDesignable(kind) && (
          <DatagenItem
            target={{ kind: "sql", connId: row.connId, database: row.db, schema: kind === "postgres" ? schema : null, tables: [] }}
          />
        )}
        {kind === "mongodb" && <DatagenItem target={{ kind: "mongo", connId: row.connId, database: row.db, collection: null }} />}
        <ContextMenuSeparator />
        <ContextMenuItem onSelect={() => copy(row.type === "schema" ? row.schema : row.db)}>
          <Copy />
          {tr("sidebar.copyName")}</ContextMenuItem>
      </Shell>
    );
  }

  const cfg = row.cfg;
  const connected = c.status[cfg.id]?.state === "connected";
  return (
    <Shell>
      <ContextMenuItem onSelect={() => tabs.newQuery({ connId: cfg.id })}>
        {cfg.kind === "redis" ? <Terminal /> : <SquareTerminal />}
        {cfg.kind === "redis" ? tr("sidebar.newConsole") : tr("sidebar.newQuery")}
      </ContextMenuItem>
      <ContextMenuItem onSelect={() => void c.refresh(cfg.id)}>
        <RefreshCw />
        {tr("sidebar.refresh")}</ContextMenuItem>
      <ContextMenuItem shortcut={SHORTCUT_LABELS.server_status} onSelect={() => tabs.openStatus(cfg.id)}>
        <Activity />
        {tr("sidebar.serverStatus")}</ContextMenuItem>
      {cfg.kind !== "sqlite" && (
        <ContextMenuItem shortcut={SHORTCUT_LABELS.users} onSelect={() => tabs.openUsers(cfg.id)}>
          <ShieldCheck />
          {tr("sidebar.usersPrivileges")}</ContextMenuItem>
      )}
      <ContextMenuItem onSelect={() => tabs.openBackup(cfg.id)}>
        <ArchiveRestore />
        {tr("backup.menuItem")}</ContextMenuItem>
      <ContextMenuItem onSelect={() => tabs.openHealth(cfg.id)}>
        <Stethoscope />
        {tr("health.menuItem")}</ContextMenuItem>
      <ContextMenuItem onSelect={() => openFindInDatabase({ connId: cfg.id, database: c.defaultDatabase(cfg.id), schema: null })}>
        <SearchCode />
        {tr("find.menuItem")}</ContextMenuItem>
      {cfg.kind === "redis" ? (
        <>
          <ContextMenuItem disabled title={tr("qa.redisReason")}>
            <MessagesSquare />
            {tr("qa.menuRedis")}</ContextMenuItem>
          <ContextMenuItem title={tr("qa.redisReason")} onSelect={() => tabs.newQuery({ connId: cfg.id })}>
            <span className="size-3.5" />
            {tr("qa.openRedisConsole")}</ContextMenuItem>
        </>
      ) : (
        <ContextMenuItem onSelect={() => tabs.openQa(cfg.id)}>
          <MessagesSquare />
          {tr("qa.menuItem")}</ContextMenuItem>
      )}
      {hasSystemDatabases(c, cfg) && (
        <ContextMenuItem onSelect={() => void c.setShowSystemDatabases(cfg.id, !cfg.showSystemDatabases)}>
          {cfg.showSystemDatabases ? <Check /> : <span className="size-3.5" />}
          {tr("sidebar.showSystemDatabases")}</ContextMenuItem>
      )}
      {connected ? (
        <ContextMenuItem onSelect={() => void c.disconnect(cfg.id)}>
          <Unplug />
          {tr("sidebar.disconnect")}</ContextMenuItem>
      ) : (
        <ContextMenuItem onSelect={() => void c.expandConnection(cfg.id)}>
          <Plug />
          {tr("sidebar.connect")}</ContextMenuItem>
      )}
      <ContextMenuSeparator />
      <ContextMenuItem onSelect={() => useUi.getState().openEditConnection(cfg.id)}>
        <Pencil />
        {tr("sidebar.editConnection")}</ContextMenuItem>
      <ContextMenuItem onSelect={() => copy(cfg.name)}>
        <Copy />
        {tr("sidebar.copyName")}</ContextMenuItem>
      <ContextMenuItem onSelect={() => useUi.getState().openConnExport([cfg.id])}>
        <FileOutput />
        {tr("sidebar.exportConnection")}</ContextMenuItem>
      <ContextMenuSeparator />
      <ContextMenuItem
        destructive
        onSelect={() => void deleteConnection(cfg)}
      >
        <Trash2 />
        {tr("sidebar.deleteConnectionMenu")}</ContextMenuItem>
    </Shell>
  );
}

/** 删除连接 (its confirmation: notes and backups opt-in). */
async function deleteConnection(cfg: ConnectionConfig) {
  const c = useConnections.getState();
  // Notes about its databases live apart from the profile: deleting them too is opt-in
  // (unticked, Cancel focused), since they may be hours of writing.
  const hasNotes = await notesApi.has(cfg.id).catch(() => false);
  // 1.12.0: its backups stay (under "Deleted connections" in Settings) unless ticked.
  const backups = await import("@/lib/backup")
    .then((m) => m.backupApi.usage())
    .then((u) => u.byConn.find((b) => b.connId === cfg.id && b.count > 0) ?? null)
    .catch(() => null);
  const backupBox = backups
    ? { label: tr("backup.alsoDeleteBackups", { count: backups.count, size: formatBytes(backups.bytes) }), warning: tr("backup.alsoDeleteBackupsWarning") }
    : undefined;
  const r = await confirmWithOption({
    title: tr("sidebar.deleteConnection"),
    message: tr("sidebar.deleteConnectionSavedPasswordSSH", { name: cfg.name, notesNote: hasNotes ? tr("sidebar.connectionHasDatabaseNotesTable") : "" }),
    tone: "danger",
    confirmLabel: tr("sidebar.delete"),
    checkbox: hasNotes ? { label: tr("sidebar.alsoDeleteDatabaseNotes"), warning: tr("sidebar.deletedNotesCantRecoveredExported") } : backupBox,
    checkbox2: hasNotes ? backupBox : undefined,
  });
  if (!r.ok) return;
  const dropNotes = !hasNotes || r.checked;
  const dropBackups = !!backupBox && (hasNotes ? r.checked2 : r.checked);
  if (await useTabs.getState().closeTabsOf(cfg.id)) {
    const left = await c.remove(cfg.id, !dropNotes, dropBackups);
    if (left) await confirmAction({ title: tr("conn.deletedBackupsLeft"), message: left, confirmLabel: tr("common.close") });
  }
}

/** Rename / copy / truncate / drop (loaded on first use). */
function tableOp(connId: string, table: TableRef, kind: TableOpKind) {
  void import("@/stores/tableOps").then((m) => m.runTableOp(connId, table, kind));
}

/** Deletes a key from the tree's context menu, on a short-lived session. */
async function deleteKey(connId: string, db: number, key: ScannedKey["key"]) {
  const from = seenOf(placeNow(connId));
  const cfg = useConnections.getState().getConfig(connId);
  const ok = await confirmAction({
    title: tr("sidebar.deleteKeyTitle"),
    message: tr("sidebar.deleteKeyDbCantUndone", { db }),
    detail: bytesText(key),
    confirmLabel: tr("sidebar.delete"),
    tone: cfg?.environment === "prod" ? "prod" : "danger",
  });
  if (!ok) return;
  let sid: string | null = null;
  try {
    sid = await api.openSession(connId, null, false, from);
    await api.redisWrite(sid, from, db, { op: "delete", keys: [key] });
  } catch (e) {
    // Cancelled in the backup dialog: nothing more to say.
    if (toDbError(e).code === "BACKUP_NOT_RUN") return;
    await confirmAction({ title: tr("sidebar.couldntDelete"), message: toDbError(e).message, confirmLabel: tr("common.close") });
    return;
  } finally {
    if (sid) void api.closeSession(sid).catch(() => {});
  }
  const c = useConnections.getState();
  c.dropKey(connId, db, key);
  void c.refreshRedisCounts(connId);
  const tabs = useTabs.getState();
  for (const t of tabs.tabs) {
    if (t.kind === "redisKey" && !t.keyNotKept && t.connId === connId && t.db === db && sameBytes(t.key, key)) void tabs.closeTab(t.id);
  }
}
