// 服务器状态: who is connected, what runs, who waits for whom, sizes; ending a query or a session.
// One tab per connection, on a connection of its own (never a tab's session). Refreshes on a
// timer only while the tab is shown and the window visible. Loaded the first time it opens.
import { writeText } from "@/lib/clipboard";
import {
  Activity,
  AlertTriangle,
  ArrowDown,
  ArrowUp,
  Ban,
  Copy,
  Database,
  Gauge,
  HardDrive,
  Link2,
  ListTree,
  Lock,
  Network,
  Pause,
  Play,
  Plug,
  RefreshCw,
  Search,
  ShieldCheck,
  SquareTerminal,
  MessagesSquare,
  Stethoscope,
  Timer,
  Unplug,
  Wrench,
  X,
} from "lucide-react";
import { type ReactNode, useCallback, useEffect, useMemo, useRef, useState } from "react";

import { DbIcon } from "@/components/connection/DbIcon";
import { RedisNodesView } from "@/components/redis/RedisNodesView";
import { Banner } from "@/components/schemaDiff/shared";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Input } from "@/components/ui/input";
import { toDbError } from "@/lib/api";
import { registerTabActions, tabActions } from "@/lib/commands";
import {
  databasesOf,
  DEFAULT_SORT,
  filterSessions,
  formatBytesShort,
  formatElapsed,
  formatMicros,
  formatRate,
  isLong,
  killChoices,
  type KillMode,
  killMessage,
  loadPrefs,
  lockChains,
  type MaintenanceResult,
  ownLabel,
  type Rate,
  rates,
  REFRESH_CHOICES,
  savePrefs,
  type SessionRow,
  type Sizes,
  type Snapshot,
  type SortKey,
  type SortSpec,
  sortSessions,
  type SqliteAction,
  statementText,
  statusApi,
  type StatusOpened,
  type StatusPrefs,
} from "@/lib/serverStatus";
import type { DbError, DbKind } from "@/lib/types";
import { cn } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { type StatusTab, statusHooks, useTabs } from "@/stores/tabs";
import { locale, tr } from "@/i18n";

/** Tab id → its status connection, so closing the tab closes it. */
const monitors = new Map<string, string>();
statusHooks.close = (tabId) => {
  const id = monitors.get(tabId);
  monitors.delete(tabId);
  if (id) void statusApi.close(id).catch(() => {});
};

type View = "nodes" | "sessions" | "locks" | "sizes" | "slowlog";

function copy(text: string) {
  void writeText(text).catch(() => navigator.clipboard?.writeText(text));
}

function useWindowVisible(): boolean {
  const [visible, setVisible] = useState(() => document.visibilityState === "visible");
  useEffect(() => {
    const on = () => setVisible(document.visibilityState === "visible");
    document.addEventListener("visibilitychange", on);
    return () => document.removeEventListener("visibilitychange", on);
  }, []);
  return visible;
}

export default function ServerStatusTabView({ tab, active }: { tab: StatusTab; active: boolean }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const connState = useConnections((s) => s.status[tab.connId]?.state ?? "idle");
  const patchTab = useTabs((s) => s.patchTab);
  const tabs = useTabs((s) => s.tabs);
  const windowVisible = useWindowVisible();
  const kind: DbKind = cfg?.kind ?? "postgres";

  const [opened, setOpened] = useState<StatusOpened | null>(null);
  const [openError, setOpenError] = useState<DbError | null>(null);
  const [error, setError] = useState<DbError | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [snap, setSnap] = useState<Snapshot | null>(null);
  const prev = useRef<Snapshot | null>(null);
  const [rateList, setRateList] = useState<Rate[]>([]);
  const [prefs, setPrefs] = useState<StatusPrefs>(loadPrefs);
  const [paused, setPaused] = useState(false);
  const [loading, setLoading] = useState(false);
  const inFlight = useRef(false);
  const topology = kind === "redis" ? (cfg?.redis ?? null) : null;
  const [view, setView] = useState<View>(kind === "sqlite" ? "sizes" : topology ? "nodes" : "sessions");
  const [selected, setSelected] = useState<string | null>(null);
  const [sort, setSort] = useState<SortSpec>(DEFAULT_SORT);
  const [dbFilter, setDbFilter] = useState<string | null>(null);
  const [search, setSearch] = useState("");
  const [sizes, setSizes] = useState<Sizes | null>(null);
  const [sizesDb, setSizesDb] = useState<string | null>(null);
  const [sizesLoading, setSizesLoading] = useState(false);
  const [nodeCount, setNodeCount] = useState<number | null>(null);

  const updatePrefs = (p: Partial<StatusPrefs>) =>
    setPrefs((cur) => {
      const next = { ...cur, ...p };
      savePrefs(next);
      return next;
    });

  // ---- Connection of its own ------------------------------------------------------------
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    let cancelled = false;
    let id: string | null = null;
    void (async () => {
      setOpenError(null);
      const conns = useConnections.getState();
      if (conns.status[tab.connId]?.state !== "connected" && !(await conns.connect(tab.connId))) {
        if (!cancelled) setOpenError({ kind: "connection", message: tr("users.notConnectedDatabase") });
        return;
      }
      try {
        const o = await statusApi.open(tab.connId);
        if (cancelled) {
          void statusApi.close(o.id).catch(() => {});
          return;
        }
        id = o.id;
        monitors.set(tab.id, o.id);
        prev.current = null;
        setOpened(o);
      } catch (e) {
        if (!cancelled) setOpenError(toDbError(e));
      }
    })();
    return () => {
      cancelled = true;
      if (id) {
        monitors.delete(tab.id);
        void statusApi.close(id).catch(() => {});
      }
      setOpened(null);
    };
  }, [tab.connId, tab.id, attempt]);

  // 断开连接 in the sidebar: the page lets go of its connection too.
  const wasConnected = useRef(false);
  useEffect(() => {
    if (connState === "connected") wasConnected.current = true;
    else if (connState === "idle" && wasConnected.current && opened) {
      wasConnected.current = false;
      monitors.delete(tab.id);
      void statusApi.close(opened.id).catch(() => {});
      setOpened(null);
      setOpenError({ kind: "connection", message: tr("users.connectionWasLost") });
    }
  }, [connState, opened, tab.id]);

  // ---- Refresh ----------------------------------------------------------------------------
  const refresh = useCallback(async () => {
    if (!opened || inFlight.current) return;
    inFlight.current = true;
    setLoading(true);
    try {
      const s = await statusApi.snapshot(opened.id);
      setRateList(rates(prev.current, s));
      prev.current = s;
      setSnap(s);
      setError(null);
    } catch (e) {
      setError(toDbError(e));
    } finally {
      inFlight.current = false;
      setLoading(false);
    }
  }, [opened]);

  const shown = active && windowVisible;
  useEffect(() => {
    if (!opened || !shown) return;
    // Coming back to the tab: fresh numbers right away if the last ones are old.
    const age = Date.now() - (prev.current?.at ?? 0);
    if (!prev.current || age > Math.max(prefs.refreshMs, 2000)) void refresh();
    if (paused || prefs.refreshMs === 0) return;
    const t = window.setInterval(() => void refresh(), prefs.refreshMs);
    return () => window.clearInterval(t);
  }, [opened, shown, paused, prefs.refreshMs, refresh]);

  useEffect(() => registerTabActions(tab.id, { refresh: () => void (view === "sizes" ? loadSizes(sizesDb) : refresh()) }));

  const loadSizes = useCallback(
    async (database: string | null) => {
      if (!opened) return;
      setSizesLoading(true);
      try {
        const s = await statusApi.sizes(opened.id, database);
        setSizes(s);
        setSizesDb(s.database);
      } catch (e) {
        setError(toDbError(e));
      } finally {
        setSizesLoading(false);
      }
    },
    [opened],
  );
  useEffect(() => {
    if (opened && view === "sizes" && !sizes && !sizesLoading) void loadSizes(kind === "mysql" ? (opened.database ?? null) : null);
  }, [opened, view, sizes, sizesLoading, loadSizes, kind]);

  useEffect(() => {
    if (!notice) return;
    const t = window.setTimeout(() => setNotice(null), 3000);
    return () => window.clearTimeout(t);
  }, [notice]);

  // ---- Derived ------------------------------------------------------------------------------
  const tabTitle = useCallback((sid: string) => tabs.find((t) => t.sessionId === sid)?.title ?? null, [tabs]);
  const rows = useMemo(() => {
    if (!snap) return [];
    const f = filterSessions(snap.sessions, { hideIdle: prefs.hideIdle, showSystem: prefs.showSystem, database: dbFilter, search }, snap.locks);
    return sortSessions(f, sort);
  }, [snap, prefs.hideIdle, prefs.showSystem, dbFilter, search, sort]);
  const dbs = useMemo(() => (snap ? databasesOf(snap.sessions) : []), [snap]);
  const chains = useMemo(() => (snap ? lockChains(snap.locks, snap.sessions) : []), [snap]);
  const waitingIds = useMemo(() => new Set(snap?.sessions.filter((s) => s.lockWait).map((s) => s.id) ?? []), [snap]);
  const blockerIds = useMemo(() => new Set(snap?.locks.map((l) => l.blocking) ?? []), [snap]);
  const longCount = snap ? snap.sessions.filter((r) => isLong(r, prefs.longSecs)).length : 0;
  const sel = snap?.sessions.find((r) => r.id === selected) ?? null;

  useEffect(() => {
    if (!snap) {
      patchTab(tab.id, { busy: !opened && !openError, status: openError ? { text: openError.message, tone: "error" } : null });
      return;
    }
    const parts = [kind === "sqlite" ? null : tr("status.sessionsCountOperations", { sessionsCount: snap.sessions.length, unit: kind === "mongodb" ? tr("status.operations") : kind === "redis" ? tr("status.clients") : tr("status.sessions") })];
    if (longCount) parts.push(tr("status.runningOverS", { longCount, longSecs: prefs.longSecs }));
    if (snap.locks.length) parts.push(tr("status.lockWaits", { locksCount: snap.locks.length }));
    parts.push(tr("status.refreshTookMs", { ms: snap.tookMs < 1 ? "<1" : Math.round(snap.tookMs) }));
    patchTab(tab.id, {
      busy: false,
      status: error ? { text: tr("status.refreshFailed", { message: error.message }), tone: "error" } : { text: parts.filter(Boolean).join(" · "), tone: "muted" },
    });
  }, [snap, error, openError, opened, longCount, prefs.longSecs, kind, tab.id, patchTab]);

  // ---- Actions ------------------------------------------------------------------------------
  const kill = async (r: SessionRow, mode: KillMode) => {
    if (!opened || !cfg) return;
    const k = killChoices(kind, r);
    const prod = cfg.environment === "prod";
    const dbName = r.database ?? opened.database ?? cfg.name;
    const label = mode === "query" ? k.queryLabel : k.sessionLabel;
    const ok = await confirmAction({
      title: label,
      message: killMessage(kind, r, mode) + (prod ? tr("status.connectionMarkedProduction") : ""),
      detail: r.query ?? r.command ?? undefined,
      confirmLabel: label,
      tone: prod ? "prod" : "danger",
      typeToConfirm: prod ? dbName : undefined,
      typeLabel: tr("users.typeDatabaseName"),
    });
    if (!ok) return;
    try {
      await statusApi.kill(opened.id, r.id, mode);
      setNotice(tr("status.done", { label, id: r.id }));
      await refresh();
    } catch (e) {
      setError(toDbError(e));
    }
  };

  const openInTab = (r: SessionRow, explain: boolean) => {
    const text = statementText(kind, r);
    if (!text) return;
    const id = useTabs.getState().newQuery({ connId: tab.connId, database: r.database ?? undefined, sql: text, from: tab.from });
    if (!id || !explain) return;
    // The editor registers its actions once mounted.
    const started = Date.now();
    const tryExplain = () => {
      const a = tabActions(id)?.explain;
      if (a) a("estimate");
      else if (Date.now() - started < 3000) window.setTimeout(tryExplain, 80);
    };
    window.setTimeout(tryExplain, 80);
  };

  const sqlite = async (action: SqliteAction) => {
    if (!opened || !cfg) return;
    const what = { integrityCheck: tr("status.integrityCheck"), vacuum: "VACUUM", analyze: "ANALYZE" }[action];
    if (action !== "integrityCheck") {
      const prod = cfg.environment === "prod";
      const ok = await confirmAction({
        title: tr("status.run", { what }),
        message:
          action === "vacuum"
            ? tr("status.vacuumRewritesWholeDatabaseFile")
            : tr("status.analyzeScansTablesIndexesUpdates"),
        confirmLabel: tr("common.run"),
        tone: prod ? "prod" : "default",
        typeToConfirm: prod ? (opened.database ?? "main") : undefined,
        typeLabel: tr("users.typeDatabaseName"),
      });
      if (!ok) return;
    }
    setLoading(true);
    try {
      const r: MaintenanceResult = await statusApi.sqlite(opened.id, action);
      if (action === "integrityCheck") {
        if (r.ok) setNotice(tr("status.integrityCheckPassed", { elapsedMs: formatElapsed(r.elapsedMs) }));
        else setError({ kind: "query", message: tr("status.integrityCheckFoundProblems", { messagesCount: r.messages.length }), detail: r.messages.join("\n") });
      } else {
        const sizeNote = r.before != null && r.after != null ? tr("status.file", { before: formatBytesShort(r.before), after: formatBytesShort(r.after) }) : "";
        setNotice(tr("status.whatDone", { what, elapsedMs: formatElapsed(r.elapsedMs), sizeNote }));
      }
      prev.current = null;
      setSizes(null);
      await refresh();
    } catch (e) {
      setError(toDbError(e));
    } finally {
      setLoading(false);
    }
  };

  // ---- Render -------------------------------------------------------------------------------
  if (!cfg) return null;
  const sessionWord = kind === "mongodb" ? tr("status.operationsTitle") : kind === "redis" ? tr("status.clientsTitle") : tr("status.sessionsTitle");
  const views: { id: View; label: string; icon: ReactNode; count?: number; show: boolean }[] = [
    { id: "nodes", label: topology?.mode === "sentinel" ? tr("status.replicationSentinel") : tr("status.clusterNodes"), icon: <Network />, count: nodeCount ?? undefined, show: !!topology },
    { id: "sessions", label: sessionWord, icon: <Activity />, count: snap?.sessions.length, show: kind !== "sqlite" },
    { id: "locks", label: tr("status.lockWaitsTitle"), icon: <Lock />, count: snap?.locks.length || snap?.sessions.filter((s) => s.lockWait).length, show: kind !== "sqlite" && kind !== "redis" },
    { id: "slowlog", label: tr("status.slowLog"), icon: <Timer />, count: snap?.slowlog.length, show: kind === "redis" },
    { id: "sizes", label: kind === "sqlite" ? tr("status.tableSizes") : kind === "redis" ? tr("status.keysPerDatabase") : tr("status.sizes"), icon: <HardDrive />, show: true },
  ];

  return (
    <div className={cn("relative flex h-full min-h-0 flex-col bg-background", !active && "hidden")}>
      {/* Toolbar */}
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border px-3 py-2">
        <DbIcon kind={kind} className="size-4" />
        <span className="text-[13px] font-medium">{cfg.name}</span>
        {cfg.environment === "prod" && <span className="rounded bg-prod px-1.5 py-px text-[10.5px] font-semibold text-white">{tr("schemaDiff.productionLabel")}</span>}
        {opened?.serverVersion && <span className="text-[11.5px] text-muted-foreground">{opened.serverVersion}</span>}
        <div className="ml-auto flex items-center gap-1.5">
          {kind !== "sqlite" && (
            <label className="flex items-center gap-1 text-[12px] text-muted-foreground" title={tr("status.statementsRunningLongerThanShown")}>
              {tr("status.longQuery")}<Input
                type="number"
                min={1}
                className="h-6 w-14 px-1.5 text-right text-[12px] tabular-nums"
                value={prefs.longSecs}
                onChange={(e) => {
                  const n = Number(e.target.value);
                  if (n > 0) updatePrefs({ longSecs: n });
                }}
              />
              {tr("status.s")}</label>
          )}
          <div className="mx-1 h-4 w-px bg-border" />
          <label className="flex items-center gap-1 text-[12px] text-muted-foreground">
            {tr("status.autoRefresh")}<select
              className="h-6 rounded-md border border-input bg-background px-1 text-[12px] text-foreground"
              value={prefs.refreshMs}
              onChange={(e) => {
                updatePrefs({ refreshMs: Number(e.target.value) });
                setPaused(false);
              }}
            >
              {REFRESH_CHOICES.map((ms) => (
                <option key={ms} value={ms}>
                  {ms === 0 ? tr("status.off") : tr("er.s", { seconds: ms / 1000 })}
                </option>
              ))}
            </select>
          </label>
          {prefs.refreshMs > 0 && (
            <Button variant="ghost" size="icon-sm" title={paused ? tr("status.resumeAutoRefresh") : tr("status.pauseAutoRefresh")} onClick={() => setPaused((p) => !p)}>
              {paused ? <Play /> : <Pause />}
            </Button>
          )}
          <Button variant="ghost" size="sm" disabled={!opened || loading} title={tr("users.refreshR")} onClick={() => void (view === "sizes" ? loadSizes(sizesDb) : refresh())}>
            <RefreshCw className={cn((loading || sizesLoading) && "animate-spin")} />
            {tr("sidebar.refresh")}</Button>
          <Button variant="ghost" size="sm" onClick={() => useTabs.getState().openHealth(tab.connId)}>
            <Stethoscope />
            {tr("health.button")}
          </Button>
          {cfg?.kind !== "redis" && (
            <Button variant="ghost" size="sm" onClick={() => useTabs.getState().openQa(tab.connId)}>
              <MessagesSquare />
              {tr("qa.button")}
            </Button>
          )}
        </div>
      </div>

      {openError && !opened && (
        <div className="flex flex-1 flex-col items-center justify-center gap-3 px-8 text-center">
          <Unplug className="size-8 text-muted-foreground/60" />
          <div className="text-[14px] font-medium">{openError.message}</div>
          {openError.hint && <div className="max-w-[520px] text-[12.5px] text-muted-foreground">{openError.hint}</div>}
          <Button size="sm" onClick={() => setAttempt((n) => n + 1)}>
            <Plug />
            {tr("status.reconnect")}</Button>
        </div>
      )}

      {!openError && !snap && (
        <div className="flex flex-1 items-center justify-center text-[12.5px] text-muted-foreground">
          <RefreshCw className="mr-2 size-3.5 animate-spin" />
          {tr("status.readingServerStatus")}</div>
      )}

      {snap && (
        <>
          <Metrics snap={snap} rates={rateList} kind={kind} />
          {error && (
            <Banner tone="error" onClose={() => setError(null)}>
              <div>{error.message}</div>
              {error.hint && <div className="mt-0.5 text-[12px] opacity-90">{error.hint}</div>}
              {error.detail && <pre className="mt-1 max-h-32 overflow-auto font-mono text-[11.5px] whitespace-pre-wrap opacity-80">{error.detail}</pre>}
            </Banner>
          )}
          {/* Floats, so the page does not jump under the pointer when it comes and goes. */}
          {notice && (
            <div role="status" className="pointer-events-none absolute top-12 left-1/2 z-20 -translate-x-1/2 rounded-md border border-success/40 bg-popover px-3 py-1.5 text-[12.5px] text-success shadow-lg">
              {notice}
            </div>
          )}
          {snap.notices
            .filter((n) => n.scope !== "sizes" && (n.scope !== "slowlog" || view === "slowlog") && (n.scope !== "locks" || view === "locks"))
            .map((n, i) => (
              <Banner key={i} tone="warning">
                <span className="font-medium">{tr("users.messageStop", { message: n.message })}</span>
                {n.hint && <span className="ml-1 opacity-90">{n.hint}</span>}
              </Banner>
            ))}

          {kind === "sqlite" ? (
            <SqliteActions busy={loading} onRun={(a) => void sqlite(a)} />
          ) : (
            <div className="flex shrink-0 items-center gap-0.5 border-b border-border px-2 pt-1.5">
              {views
                .filter((v) => v.show)
                .map((v) => (
                  <button
                    key={v.id}
                    className={cn(
                      "-mb-px flex items-center gap-1.5 border-b-2 px-2.5 pb-1.5 text-[12.5px] [&_svg]:size-3.5",
                      view === v.id ? "border-primary font-medium text-foreground" : "border-transparent text-muted-foreground hover:text-foreground",
                    )}
                    onClick={() => setView(v.id)}
                  >
                    {v.icon}
                    {v.label}
                    {!!v.count && (
                      <span className={cn("rounded-full px-1.5 text-[10.5px] tabular-nums", v.id === "locks" ? "bg-destructive/15 text-destructive" : "bg-muted text-muted-foreground")}>
                        {v.count}
                      </span>
                    )}
                  </button>
                ))}
              <span className="ml-auto pb-1.5 text-[11px] text-muted-foreground tabular-nums">
                {tr("status.updated", { paused: paused ? tr("status.paused") : prefs.refreshMs === 0 ? tr("status.autoRefreshOff") : !shown ? tr("status.notFrontRefreshPaused") : "", time: new Date(snap.at).toLocaleTimeString(locale(), { hour12: false }) })}
              </span>
            </div>
          )}

          {view === "sessions" && kind !== "sqlite" && (
            <>
              <div className="flex shrink-0 flex-wrap items-center gap-3 border-b border-border px-3 py-1.5 text-[12.5px]">
                <div className="relative w-[220px]">
                  <Search className="pointer-events-none absolute top-1/2 left-2 size-3.5 -translate-y-1/2 text-muted-foreground" />
                  <Input className="h-6 pl-7 text-[12px]" placeholder={tr("status.filterUserClientStatement")} value={search} onChange={(e) => setSearch(e.target.value)} />
                </div>
                <label className="inline-flex items-center gap-1.5" title={tr("status.idleSessionsHiddenExceptThose")}>
                  <input type="checkbox" className="size-3.5 accent-primary" checked={prefs.hideIdle} onChange={(e) => updatePrefs({ hideIdle: e.target.checked })} />
                  {tr("status.hideIdle")}</label>
                <label className="inline-flex items-center gap-1.5" title={tr("status.serversOwnBackgroundProcessesAutovac")}>
                  <input type="checkbox" className="size-3.5 accent-primary" checked={prefs.showSystem} onChange={(e) => updatePrefs({ showSystem: e.target.checked })} />
                  {tr("status.showBackgroundProcesses")}</label>
                {dbs.length > 1 && (
                  <label className="inline-flex items-center gap-1.5 text-muted-foreground">
                    <Database className="size-3.5" />
                    <select
                      className="h-6 rounded-md border border-input bg-background px-1 text-[12px] text-foreground"
                      value={dbFilter ?? ""}
                      onChange={(e) => setDbFilter(e.target.value || null)}
                    >
                      <option value="">{tr("status.allDatabases")}</option>
                      {dbs.map((d) => (
                        <option key={d} value={d}>
                          {d}
                        </option>
                      ))}
                    </select>
                  </label>
                )}
                <span className="ml-auto text-[11.5px] text-muted-foreground">
                  {tr("status.showing", { rowsCount: rows.length, sessionsCount: snap.sessions.length })}
                </span>
              </div>
              <SessionTable
                kind={kind}
                rows={rows}
                sort={sort}
                onSort={(key) => setSort((s) => (s.key === key ? { key, desc: !s.desc } : { key, desc: key === "running" || key === "xact" }))}
                selected={selected}
                onSelect={setSelected}
                longSecs={prefs.longSecs}
                waiting={waitingIds}
                blockers={blockerIds}
                tabTitle={tabTitle}
              />
              {sel && (
                <SessionDetail
                  kind={kind}
                  r={sel}
                  tabTitle={tabTitle}
                  onClose={() => setSelected(null)}
                  onKill={(m) => void kill(sel, m)}
                  onOpen={(explain) => openInTab(sel, explain)}
                />
              )}
            </>
          )}

          {view === "locks" && (
            <LocksView
              kind={kind}
              snap={snap}
              chains={chains}
              tabTitle={tabTitle}
              onKill={(r, m) => void kill(r, m)}
              onShow={(id) => {
                setSelected(id);
                setView("sessions");
              }}
            />
          )}

          {view === "slowlog" && <SlowLog snap={snap} />}
          {view === "nodes" && topology && (
            <RedisNodesView connId={tab.connId} mode={topology.mode} refreshKey={snap.at} onCount={setNodeCount} />
          )}

          {view === "sizes" && (
            <SizesView
              kind={kind}
              sizes={sizes}
              loading={sizesLoading}
              onPick={(db) => void loadSizes(db)}
            />
          )}
        </>
      )}
    </div>
  );
}

// ---- Metrics ----------------------------------------------------------------------------

function Metrics({ snap, rates, kind }: { snap: Snapshot; rates: Rate[]; kind: DbKind }) {
  const tiles = [
    ...snap.metrics.map((m) => ({ key: m.key, label: m.label, value: m.value, detail: m.detail, warn: m.warn })),
    ...snap.counters.map((c) => {
      const r = rates.find((x) => x.key === c.key);
      return { key: `rate-${c.key}`, label: c.label, value: r ? formatRate(r.perSec, c.key) : "…", detail: r ? undefined : tr("status.calculatedAfterNextRefresh"), warn: false };
    }),
  ];
  if (!tiles.length) return null;
  return (
    <div className="flex shrink-0 flex-wrap border-b border-border">
      {tiles.map((t) => (
        <div
          key={t.key}
          className={cn("min-w-0 flex-1 border-r border-b border-border px-3 py-2 last:border-r-0 -mb-px", kind === "sqlite" ? "basis-[150px]" : "basis-[100px]")}
          title={t.detail ?? undefined}
        >
          <div className="truncate text-[11px] text-muted-foreground">{t.label}</div>
          <div className={cn("truncate text-[17px] leading-6 font-semibold tabular-nums", t.warn && "text-warning")}>{t.value}</div>
          {t.detail && <div className="truncate text-[10.5px] text-muted-foreground">{t.detail}</div>}
        </div>
      ))}
    </div>
  );
}

// ---- Sessions -----------------------------------------------------------------------------

const COLUMNS: { key: SortKey; label: (k: DbKind) => string; width: string; right?: boolean }[] = [
  { key: "id", label: (k) => (k === "postgres" ? "PID" : k === "mongodb" ? "opid" : "ID"), width: "72px" },
  { key: "user", label: () => tr("users.userWord"), width: "minmax(70px,0.7fr)" },
  { key: "database", label: (k) => (k === "redis" ? tr("status.db") : tr("tabs.database")), width: "minmax(70px,0.7fr)" },
  { key: "client", label: () => tr("status.client"), width: "minmax(100px,1fr)" },
  { key: "state", label: () => tr("status.stateWait"), width: "minmax(110px,1fr)" },
  { key: "running", label: () => tr("status.running"), width: "84px", right: true },
  { key: "xact", label: (k) => (k === "redis" ? tr("status.idle") : tr("status.transaction")), width: "84px", right: true },
  { key: "query", label: (k) => (k === "redis" ? tr("status.lastCommand") : k === "mongodb" ? tr("status.command") : tr("status.currentStatement")), width: "minmax(200px,3fr)" },
];
const GRID = COLUMNS.map((c) => c.width).join(" ");

function SessionTable(props: {
  kind: DbKind;
  rows: SessionRow[];
  sort: SortSpec;
  onSort: (k: SortKey) => void;
  selected: string | null;
  onSelect: (id: string | null) => void;
  longSecs: number;
  waiting: Set<string>;
  blockers: Set<string>;
  tabTitle: (sid: string) => string | null;
}) {
  const { kind, rows, sort } = props;
  return (
    <div className="min-h-0 flex-1 overflow-auto">
      <div className="sticky top-0 z-[1] grid gap-2 border-b border-border bg-muted/70 px-3 py-1 text-[11.5px] font-medium text-muted-foreground backdrop-blur" style={{ gridTemplateColumns: GRID }}>
        {COLUMNS.map((c) => (
          <button key={c.key} className={cn("flex items-center gap-0.5 truncate hover:text-foreground", c.right && "justify-end")} onClick={() => props.onSort(c.key)}>
            {c.label(kind)}
            {sort.key === c.key && (sort.desc ? <ArrowDown className="size-3" /> : <ArrowUp className="size-3" />)}
          </button>
        ))}
      </div>
      {rows.length === 0 && <div className="px-3 py-8 text-center text-[12.5px] text-muted-foreground">{tr("status.noShow", { unit: kind === "redis" ? tr("status.clients") : kind === "mongodb" ? tr("status.operations") : tr("status.sessions") })}</div>}
      {rows.map((r) => {
        const long = isLong(r, props.longSecs);
        const waiting = props.waiting.has(r.id);
        const blocking = props.blockers.has(r.id);
        const own = r.own ? ownLabel(r.own, props.tabTitle) : null;
        const text = r.query ?? (kind === "redis" ? r.command : null) ?? "";
        return (
          <div
            key={r.id}
            role="row"
            aria-selected={props.selected === r.id}
            className={cn(
              "grid cursor-default items-center gap-2 border-b border-border/60 border-l-2 border-l-transparent px-3 py-[5px] text-[12px] hover:bg-hover",
              long && "bg-warning/10 hover:bg-warning/15",
              waiting && "border-l-destructive",
              blocking && !waiting && "border-l-warning",
              props.selected === r.id && "bg-primary/10 hover:bg-primary/15",
              r.idle && !long && "text-muted-foreground",
            )}
            style={{ gridTemplateColumns: GRID }}
            onClick={() => props.onSelect(props.selected === r.id ? null : r.id)}
          >
            <span className="truncate font-mono text-[11.5px] tabular-nums">{r.id}</span>
            <span className="flex min-w-0 items-center gap-1">
              <span className="truncate">{r.user ?? ""}</span>
            </span>
            <span className="truncate">{r.database ?? ""}</span>
            <span className="flex min-w-0 flex-col leading-tight">
              <span className="truncate font-mono text-[11px]">{r.client ?? (r.system ? tr("status.background") : "")}</span>
              {(own || r.app) && (
                <span className={cn("truncate text-[10.5px]", own ? "text-primary" : "text-muted-foreground")} title={own ?? r.app ?? ""}>
                  {own ?? r.app}
                </span>
              )}
            </span>
            <span className="flex min-w-0 flex-col leading-tight">
              <span className="truncate">{r.state ?? ""}</span>
              {r.wait && <span className={cn("truncate text-[10.5px]", r.lockWait ? "text-destructive" : "text-muted-foreground")}>{r.wait}</span>}
            </span>
            <span className={cn("text-right tabular-nums", long && "font-semibold text-warning")}>{formatElapsed(r.runningMs)}</span>
            <span className="text-right text-muted-foreground tabular-nums">{formatElapsed(kind === "redis" ? r.idleMs : r.xactMs)}</span>
            <span className="truncate font-mono text-[11.5px]" title={text}>
              {kind === "mongodb" && r.command && <span className="mr-1.5 text-muted-foreground">{r.command}</span>}
              {kind === "mysql" && !r.query && r.command && r.command !== "Sleep" && <span className="text-muted-foreground">{r.command}</span>}
              {text.replace(/\s+/g, " ")}
            </span>
          </div>
        );
      })}
    </div>
  );
}

function SessionDetail(props: {
  kind: DbKind;
  r: SessionRow;
  tabTitle: (sid: string) => string | null;
  onClose: () => void;
  onKill: (m: KillMode) => void;
  onOpen: (explain: boolean) => void;
}) {
  const { kind, r } = props;
  const k = killChoices(kind, r);
  const text = r.query ?? (kind === "redis" ? r.command : null);
  const facts = [
    [tr("status.connected"), r.connMs != null ? tr("status.ago", { connMs: formatElapsed(r.connMs) }) : null],
    [tr("status.transactionOpen"), formatElapsed(r.xactMs) || null],
    [tr("status.idle"), formatElapsed(r.idleMs) || null],
    [tr("status.application"), r.app],
    [tr("common.connection"), r.connection ?? null],
    [tr("status.waiting"), r.wait],
    [tr("status.blocked"), r.blockedBy.length ? r.blockedBy.join(", ") : null],
    [tr("conn.from"), r.own ? ownLabel(r.own, props.tabTitle) : null],
  ].filter((x): x is [string, string] => !!x[1]);
  const canOpen = kind !== "redis" && !!r.query;
  const canExplain = (kind === "postgres" || kind === "mysql") && !!r.query && /^\s*(\(|with|select|insert|update|delete|replace|table|values)\b/i.test(r.query);
  return (
    <div className="flex max-h-[42%] shrink-0 flex-col border-t border-border bg-muted/30">
      <div className="flex shrink-0 flex-wrap items-center gap-x-4 gap-y-1 px-3 pt-2 text-[12px]">
        <span className="font-medium">
          {kind === "mongodb" ? tr("explain.operation") : kind === "redis" ? tr("status.client") : kind === "postgres" ? tr("status.process") : tr("common.connection")} <span className="font-mono">{r.id}</span>
        </span>
        {facts.map(([label, v]) => (
          <span key={label} className="text-muted-foreground">
            {label} <span className="text-foreground">{v}</span>
          </span>
        ))}
        <Button variant="ghost" size="icon-sm" className="ml-auto" title={tr("common.close")} onClick={props.onClose}>
          <X />
        </Button>
      </div>
      {text ? (
        <pre className="selectable mx-3 mt-1.5 min-h-[2.5em] flex-1 overflow-auto rounded-md border border-border bg-background px-2.5 py-1.5 font-mono text-[11.5px] break-all whitespace-pre-wrap">{text}</pre>
      ) : (
        <div className="mx-3 mt-1.5 text-[12px] text-muted-foreground">{r.idle ? tr("status.idleNoStatementRunning") : tr("status.statementNotVisible")}</div>
      )}
      <div className="flex shrink-0 flex-wrap items-center gap-1.5 px-3 py-2">
        <Button variant="ghost" size="sm" disabled={!text} onClick={() => text && copy(text)}>
          <Copy />
          {tr("common.copy")}</Button>
        {canOpen && (
          <Button variant="ghost" size="sm" onClick={() => props.onOpen(false)}>
            <SquareTerminal />
            {tr("dataDiff.openQueryTab")}</Button>
        )}
        {canExplain && (
          <Button variant="ghost" size="sm" onClick={() => props.onOpen(true)} title={tr("status.seeEstimatedPlanNewQuery")}>
            <ListTree />
            {tr("status.plan")}</Button>
        )}
        <div className="ml-auto flex items-center gap-1.5">
          {k.reason && (
            <span className="flex items-center gap-1 text-[11.5px] text-muted-foreground">
              <ShieldCheck className="size-3.5" />
              {k.reason}
            </span>
          )}
          {(kind === "postgres" || kind === "mysql" || kind === "mongodb") && (
            <Button variant="secondary" size="sm" disabled={!k.query} onClick={() => props.onKill("query")}>
              <Ban />
              {k.queryLabel}
            </Button>
          )}
          {kind !== "mongodb" && (
            <Button variant="destructive" size="sm" disabled={!k.session} onClick={() => props.onKill("session")}>
              <Unplug />
              {k.sessionLabel}
            </Button>
          )}
        </div>
      </div>
    </div>
  );
}

// ---- Locks --------------------------------------------------------------------------------

function LocksView(props: {
  kind: DbKind;
  snap: Snapshot;
  chains: ReturnType<typeof lockChains>;
  tabTitle: (sid: string) => string | null;
  onKill: (r: SessionRow, m: KillMode) => void;
  onShow: (id: string) => void;
}) {
  const { kind, snap, chains } = props;
  const waiting = snap.sessions.filter((s) => s.lockWait);
  if (!chains.length && !waiting.length) {
    return (
      <div className="flex flex-1 flex-col items-center justify-center gap-2 text-center text-[12.5px] text-muted-foreground">
        <Lock className="size-7 text-muted-foreground/50" />
        {tr("status.noSessionsWaitingLocksNow")}</div>
    );
  }
  if (!snap.lockChain) {
    // MongoDB: who waits, not for whom.
    return (
      <div className="min-h-0 flex-1 overflow-auto p-3">
        {waiting.map((r) => (
          <ChainRow key={r.id} kind={kind} r={r} id={r.id} depth={0} head={false} tabTitle={props.tabTitle} onKill={props.onKill} onShow={props.onShow} />
        ))}
      </div>
    );
  }
  return (
    <div className="min-h-0 flex-1 overflow-auto p-3">
      <div className="mb-2 text-[12px] text-muted-foreground">{tr("status.startingTopBlockerHoldsLock")}</div>
      {chains.map((n, i) => (
        <ChainRow
          key={`${n.id}-${i}`}
          kind={kind}
          r={n.row}
          id={n.id}
          depth={n.depth}
          head={n.depth === 0}
          behind={n.behind}
          lock={n.wait?.lock ?? null}
          object={n.wait?.object ?? null}
          cycle={n.cycle}
          tabTitle={props.tabTitle}
          onKill={props.onKill}
          onShow={props.onShow}
        />
      ))}
    </div>
  );
}

function ChainRow(props: {
  kind: DbKind;
  r: SessionRow | null;
  id: string;
  depth: number;
  head: boolean;
  behind?: number;
  lock?: string | null;
  object?: string | null;
  cycle?: boolean;
  tabTitle: (sid: string) => string | null;
  onKill: (r: SessionRow, m: KillMode) => void;
  onShow: (id: string) => void;
}) {
  const { r, kind } = props;
  const k = r ? killChoices(kind, r) : null;
  return (
    <div className="relative" style={{ paddingLeft: props.depth * 26 }}>
      {props.depth > 0 && <div className="absolute top-0 bottom-1/2 border-b border-l border-border" style={{ left: props.depth * 26 - 16, width: 12 }} />}
      <div className={cn("mb-1.5 rounded-md border px-2.5 py-1.5 text-[12px]", props.head ? "border-warning/50 bg-warning/10" : "border-destructive/40 bg-destructive/5")}>
        <div className="flex flex-wrap items-center gap-x-2 gap-y-0.5">
          {props.head ? <Lock className="size-3.5 text-warning" /> : <Link2 className="size-3.5 text-destructive" />}
          <button className="font-mono font-medium hover:underline" title={tr("status.showSessionList")} onClick={() => props.onShow(props.id)}>
            {props.id}
          </button>
          {r && <span className="text-muted-foreground">{[r.user, r.database, r.client].filter(Boolean).join(" · ")}</span>}
          {r?.own && <span className="text-primary">{ownLabel(r.own, props.tabTitle)}</span>}
          {props.head ? (
            <span className="rounded bg-warning/20 px-1.5 text-[11px] text-warning">{tr("status.blockingSessions", { behind: props.behind })}</span>
          ) : (
            <span className="text-destructive">
              {tr("status.waitingLock", { lock: props.lock ? ` · ${props.lock}` : "", object: props.object ? ` · ${props.object}` : "", waited: r?.runningMs != null ? tr("status.waited", { runningMs: formatElapsed(r.runningMs) }) : "" })}
            </span>
          )}
          {props.cycle && <span className="rounded bg-destructive/15 px-1.5 text-[11px] text-destructive">{tr("status.circularWaitDeadlockServerRoll")}</span>}
          {props.head && r?.xactMs != null && <span className="text-muted-foreground">{tr("status.transactionOpenXactms", { xactMs: formatElapsed(r.xactMs) })}</span>}
          {props.head && r?.state && <span className="text-muted-foreground">{r.state}</span>}
          {r && k && !props.cycle && (
            <span className="ml-auto flex items-center gap-1">
              {k.query && kind !== "redis" && (
                <Button variant="ghost" size="sm" onClick={() => props.onKill(r, "query")}>
                  <Ban />
                  {k.queryLabel}
                </Button>
              )}
              {k.session && (
                <Button variant={props.head ? "destructive" : "ghost"} size="sm" onClick={() => props.onKill(r, "session")}>
                  <Unplug />
                  {k.sessionLabel}
                </Button>
              )}
              {!k.query && !k.session && k.reason && <span className="text-[11px] text-muted-foreground">{k.reason}</span>}
            </span>
          )}
        </div>
        {(r?.query ?? r?.command) && <div className="mt-1 truncate font-mono text-[11.5px] text-foreground/80" title={r?.query ?? ""}>{(r?.query ?? r?.command ?? "").replace(/\s+/g, " ")}</div>}
        {!r && <div className="mt-1 text-[11.5px] text-muted-foreground">{tr("status.sessionIsntListMayHave")}</div>}
      </div>
    </div>
  );
}

// ---- Redis slow log ---------------------------------------------------------------------------

function SlowLog({ snap }: { snap: Snapshot }) {
  if (!snap.slowlog.length) {
    return <div className="flex flex-1 items-center justify-center text-[12.5px] text-muted-foreground">{tr("status.slowLogEmpty")}</div>;
  }
  return (
    <div className="min-h-0 flex-1 overflow-auto">
      <div className="sticky top-0 grid grid-cols-[60px_150px_90px_minmax(0,1fr)_150px] gap-2 border-b border-border bg-muted/70 px-3 py-1 text-[11.5px] font-medium text-muted-foreground backdrop-blur">
        <span>ID</span>
        <span>{tr("status.time")}</span>
        <span className="text-right">{tr("status.duration")}</span>
        <span>{tr("status.command")}</span>
        <span>{tr("status.client")}</span>
      </div>
      {snap.slowlog.map((e) => (
        <div key={e.id} className="grid grid-cols-[60px_150px_90px_minmax(0,1fr)_150px] gap-2 border-b border-border/60 px-3 py-1 text-[12px]">
          <span className="font-mono tabular-nums">{e.id}</span>
          <span className="tabular-nums">{new Date(e.at * 1000).toLocaleString(locale(), { hour12: false })}</span>
          <span className={cn("text-right tabular-nums", e.micros >= 100_000 && "font-semibold text-warning")}>{formatMicros(e.micros)}</span>
          <span className="selectable truncate font-mono text-[11.5px]" title={e.command}>
            {e.command}
          </span>
          <span className="truncate font-mono text-[11px] text-muted-foreground">{[e.client, e.name].filter(Boolean).join(" · ")}</span>
        </div>
      ))}
    </div>
  );
}

// ---- Sizes ------------------------------------------------------------------------------------

function SizesView({ kind, sizes, loading, onPick }: { kind: DbKind; sizes: Sizes | null; loading: boolean; onPick: (db: string | null) => void }) {
  if (!sizes) {
    return (
      <div className="flex flex-1 items-center justify-center text-[12.5px] text-muted-foreground">
        <RefreshCw className="mr-2 size-3.5 animate-spin" />
        {tr("status.readingSizes")}</div>
    );
  }
  const maxDb = Math.max(1, ...sizes.databases.map((d) => (kind === "redis" ? (d.rows ?? 0) : (d.totalBytes ?? 0))));
  const maxTable = Math.max(1, ...sizes.tables.map((t) => t.totalBytes ?? 0));
  const word = kind === "mongodb" ? tr("status.collections") : tr("status.tables");
  // SQLite's dbstat only knows each b-tree's total.
  const split = sizes.tables.some((t) => t.rows != null || t.dataBytes != null || t.indexBytes != null);
  const cols = split ? "grid-cols-[minmax(0,1fr)_90px_80px_80px_90px]" : "grid-cols-[minmax(0,1fr)_90px]";
  return (
    <div className={cn("min-h-0 flex-1 overflow-auto", loading && "opacity-60")}>
      {sizes.notices.map((n, i) => (
        <Banner key={i} tone="warning">
          <span className="font-medium">{tr("users.messageStop", { message: n.message })}</span>
          {n.hint && <span className="ml-1 opacity-90">{n.hint}</span>}
        </Banner>
      ))}
      <div className="flex flex-wrap gap-6 p-3">
        {kind !== "sqlite" && sizes.databases.length > 0 && (
          <section className="w-[300px] shrink-0">
            <h3 className="mb-1.5 flex items-center gap-1.5 text-[12.5px] font-medium">
              <Database className="size-3.5" />
              {kind === "redis" ? tr("status.numberKeysPerDatabase") : tr("status.db")}
            </h3>
            {sizes.databases.map((d) => {
              const v = kind === "redis" ? (d.rows ?? 0) : (d.totalBytes ?? 0);
              const picked = sizes.database === d.name;
              return (
                <button
                  key={d.name}
                  disabled={kind === "redis"}
                  className={cn("group relative mb-0.5 block w-full overflow-hidden rounded px-2 py-1 text-left text-[12px]", kind !== "redis" && "hover:bg-hover", picked && "ring-1 ring-primary")}
                  title={kind === "redis" ? undefined : tr("status.see20Largest", { name: d.name, word })}
                  onClick={() => onPick(d.name)}
                >
                  <div className="absolute inset-y-0 left-0 bg-primary/12" style={{ width: `${(v / maxDb) * 100}%` }} />
                  <div className="relative flex justify-between gap-2">
                    <span className="truncate font-mono">{d.name}</span>
                    <span className="shrink-0 text-muted-foreground tabular-nums">{kind === "redis" ? tr("status.keys", { v: v.toLocaleString("en-US") }) : d.totalBytes == null ? tr("status.noPermission") : formatBytesShort(d.totalBytes)}</span>
                  </div>
                </button>
              );
            })}
          </section>
        )}
        {kind !== "redis" && (
          <section className="min-w-[420px] flex-1">
            <h3 className="mb-1.5 flex items-center gap-1.5 text-[12.5px] font-medium">
              <Gauge className="size-3.5" />
              {kind === "sqlite" ? tr("status.largestTablesIndexes", { tablesCount: sizes.tables.length }) : tr("status.largest", { tablesCount: sizes.tables.length || 20, word })}
              {sizes.database && <span className="font-mono font-normal text-muted-foreground">· {sizes.database}</span>}
              {kind === "mysql" && sizes.database && (
                <button className="ml-1 text-[11.5px] font-normal text-primary hover:underline" onClick={() => onPick(null)}>
                  {tr("status.seeAllDatabases")}</button>
              )}
            </h3>
            <div className={cn("grid gap-2 border-b border-border px-2 py-1 text-[11.5px] font-medium text-muted-foreground", cols)}>
              <span>{tr("common.name")}</span>
              {split && (
                <>
                  <span className="text-right">{kind === "mongodb" ? tr("status.documents") : tr("status.rowsEstimated")}</span>
                  <span className="text-right">{tr("status.data")}</span>
                  <span className="text-right">{tr("design.indexes")}</span>
                </>
              )}
              <span className="text-right">{tr("status.total")}</span>
            </div>
            {sizes.tables.length === 0 && <div className="px-2 py-4 text-[12px] text-muted-foreground">{tr("status.no", { word })}</div>}
            {sizes.tables.map((t) => (
              <div key={`${t.schema ?? ""}.${t.name}`} className={cn("relative grid gap-2 border-b border-border/50 px-2 py-1 text-[12px]", cols)}>
                <div className="absolute inset-y-0 left-0 bg-primary/8" style={{ width: `${((t.totalBytes ?? 0) / maxTable) * 100}%` }} />
                <span className="relative truncate font-mono text-[11.5px]">
                  {t.schema && <span className="text-muted-foreground">{t.schema}.</span>}
                  {t.name}
                </span>
                {split && (
                  <>
                    <span className="relative text-right text-muted-foreground tabular-nums">{t.rows?.toLocaleString("en-US") ?? ""}</span>
                    <span className="relative text-right tabular-nums">{formatBytesShort(t.dataBytes)}</span>
                    <span className="relative text-right tabular-nums">{formatBytesShort(t.indexBytes)}</span>
                  </>
                )}
                <span className="relative text-right font-medium tabular-nums">{formatBytesShort(t.totalBytes)}</span>
              </div>
            ))}
          </section>
        )}
      </div>
    </div>
  );
}

// ---- SQLite ---------------------------------------------------------------------------------

function SqliteActions({ busy, onRun }: { busy: boolean; onRun: (a: SqliteAction) => void }) {
  return (
    <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border px-3 py-2">
      <Wrench className="size-3.5 text-muted-foreground" />
      <span className="mr-1 text-[12.5px] text-muted-foreground">{tr("status.maintenance")}</span>
      <Button variant="secondary" size="sm" disabled={busy} onClick={() => onRun("integrityCheck")} title={tr("status.pragmaIntegrityCheckChecksPages")}>
        <ShieldCheck />
        {tr("status.integrityCheckTitle")}</Button>
      <Button variant="secondary" size="sm" disabled={busy} onClick={() => onRun("analyze")} title={tr("status.updatesStatisticsQueryPlannerUses")}>
        <Gauge />
        ANALYZE
      </Button>
      <Button variant="secondary" size="sm" disabled={busy} onClick={() => onRun("vacuum")} title={tr("status.rewritesWholeFileReclaimsFree")}>
        <AlertTriangle />
        VACUUM
      </Button>
    </div>
  );
}
