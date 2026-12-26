// 在库里查找 (1.17.0): a panel on the right that doesn't cover the tabs. Clicking a result opens
// the table in a tab of its own while the search goes on; closing the panel stops the search
// and drops the results (they were only ever in this component's memory).
import { listen } from "@tauri-apps/api/event";
import { AlertCircle, ChevronDown, ChevronRight, KeyRound, Loader2, Play, SearchCode, Square, Table2, Braces, X } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";

import { DbIcon } from "@/components/connection/DbIcon";
import { Button } from "@/components/ui/button";
import { useHoldAfterRun } from "@/hooks/useClickHold";
import { confirmAction } from "@/components/ui/confirm";
import { Input } from "@/components/ui/input";
import { toDbError } from "@/lib/api";
import {
  conclusion,
  countText,
  emptyState,
  FIND_EVENT,
  type FindEvent,
  type FindRequest,
  type FindState,
  type Hit,
  type Kind,
  kindBlocked,
  kindsFor,
  kindsToSend,
  type Mode,
  nothingToSearch,
  progressText,
  reduce,
  searchControl,
  whyText,
} from "@/lib/find";
import { dbIndex } from "@/lib/redis";
import type { DbError, DbKind } from "@/lib/types";
import { cn, formatCount } from "@/lib/utils";
import { type ConnStatus, useConnections, visibleDatabases } from "@/stores/connections";
import { useFind } from "@/stores/find";
import { useTabs } from "@/stores/tabs";
import { tr } from "@/i18n";

/** Results listed at most (one per column; Redis one per key). */
const MAX_LISTED = 2000;

const KIND_LABEL = (k: Kind, db: DbKind) =>
  ({
    text: tr("find.kindText"),
    number: tr("find.kindNumber"),
    date: tr("find.kindDate"),
    id: db === "mongodb" ? tr("find.kindIdMongo") : tr("find.kindId"),
    json: tr("find.kindJson"),
  })[k];

/** Where a search ran: results open there, whatever the form shows now. */
export interface Searched {
  connId: string;
  /** The connection's name then: the heading over the results (the form may show another). */
  name: string;
  schema: string | null;
  database: string | null;
  kind: DbKind;
  filtered: boolean;
}

/** Why the 查找 button is grey, said beside it (a grey button alone doesn't say why); `null`
 *  when it isn't. `needsDb`: MySQL and MongoDB, which search one database chosen. */
export function whyBlocked(p: { value: string; needsDb: boolean; database: string | null; status: ConnStatus | undefined; listed: boolean }): string | null {
  if (!p.value) return tr("find.needValue");
  if (!p.needsDb || p.database) return null;
  if (p.status?.state === "connecting") return tr("find.readingDatabases");
  if (p.status?.state === "error") return tr("find.databasesFailed", { message: p.status.error?.message ?? "" });
  return p.listed ? tr("find.needDatabase") : tr("find.needConnect");
}

export default function FindPanel() {
  const target = useFind((s) => s.target);
  const seq = useFind((s) => s.seq);
  const close = useFind((s) => s.close);
  const [connId, setConnId] = useState(target?.connId ?? "");
  const [database, setDatabase] = useState<string | null>(target?.database ?? null);
  const [schema, setSchema] = useState<string | null>(target?.schema ?? null);
  const cfg = useConnections((s) => s.configs.find((c) => c.id === connId));
  // Selectors hand back what the store holds; the filtered list is made here. A selector that
  // returns a new array on every read (`.filter` hiding MySQL's system databases) makes React
  // re-render forever and blanks the window (1.17.0 walk).
  const allDbs = useConnections((s) => (connId ? s.databases[connId] : undefined));
  const status = useConnections((s) => (connId ? s.status[connId] : undefined));
  const appInfo = useConnections((s) => s.appInfo);
  const dbList = useMemo(
    () => (cfg ? visibleDatabases({ databases: { [cfg.id]: allDbs ?? [] }, appInfo }, cfg) : []),
    [cfg, allDbs, appInfo],
  );
  const [value, setValue] = useState("");
  const [mode, setMode] = useState<Mode>("exact");
  const [caseSensitive, setCaseSensitive] = useState(false);
  const [ticked, setTicked] = useState<Set<Kind>>(() => new Set<Kind>(["text", "number", "date", "id", "json"]));
  const [only, setOnly] = useState("");
  const [skip, setSkip] = useState("");
  const [state, setState] = useState<FindState | null>(null);
  const [searched, setSearched] = useState<Searched | null>(null);
  const [error, setError] = useState<DbError | null>(null);
  const [stopping, setStopping] = useState(false);
  const [starting, setStarting] = useState(false);
  const [control] = useState(() => searchControl());
  const valueRef = useRef<HTMLInputElement>(null);
  // Events can come before `find_start` returns the job's id: kept until it does. Those of an
  // earlier search are dropped.
  const early = useRef(new Map<string, FindEvent[]>());
  const stale = useRef(new Set<string>());

  // Opened again from another place: the form moves there; results stay until the next search.
  useEffect(() => {
    if (!target) return;
    setConnId(target.connId);
    setDatabase(target.database);
    setSchema(target.schema);
    valueRef.current?.focus();
  }, [seq, target]);

  useEffect(() => {
    const un = listen<{ job: string; event: FindEvent }>(FIND_EVENT, (e) => {
      const { job: j, event } = e.payload;
      if (j === control.job) setState((s) => (s ? reduce(s, event) : s));
      else if (!stale.current.has(j)) {
        const list = early.current.get(j) ?? [];
        if (list.length < 20000) list.push(event);
        early.current.set(j, list);
      }
    });
    return () => {
      void un.then((f) => f());
      // Closed (or the app reloads the view) while searching: stop it on the server.
      control.drop(true);
    };
  }, [control]);

  const running = !!state && !state.ended;
  // 重新查找 comes back where Stop was: a second click meant for Stop doesn't search again.
  const startHold = useHoldAfterRun(running);
  const kind = cfg?.kind ?? null;
  // SQLite has one, Redis and PostgreSQL go by the connection's when none is chosen.
  const needsDb = !!cfg && cfg.kind !== "sqlite" && cfg.kind !== "redis" && cfg.kind !== "postgres";

  // Opened from a connection not connected yet that sets no database: connect to read the list
  // to choose from (otherwise: no list, a grey button and no word why).
  useEffect(() => {
    if (!cfg || !needsDb || database !== null || allDbs !== undefined) return;
    if (status?.state === "connecting" || status?.state === "error") return;
    void useConnections.getState().connect(cfg.id);
  }, [cfg, needsDb, database, allDbs, status?.state]);
  // The list came and nothing is chosen: the connection's own database, or the only one.
  useEffect(() => {
    if (!cfg || allDbs === undefined || database !== null) return;
    const d = useConnections.getState().defaultDatabase(cfg.id);
    if (d) setDatabase(d);
  }, [cfg, allDbs, database]);
  const blocked = cfg ? whyBlocked({ value, needsDb, database, status, listed: allDbs !== undefined }) : null;

  const start = async () => {
    if (!cfg || !value || starting) return;
    if (cfg.environment === "prod") {
      const ok = await confirmAction({
        title: tr("find.prodTitle"),
        message: tr("find.prodMessage", { name: cfg.name }),
        confirmLabel: tr("find.prodConfirm"),
        tone: "prod",
      });
      if (!ok) return;
    }
    setStarting(true);
    setError(null);
    if (control.job) stale.current.add(control.job);
    const db = cfg.kind === "sqlite" ? "main" : database;
    const req: FindRequest = {
      connId: cfg.id,
      database: db,
      schema: cfg.kind === "postgres" ? schema : null,
      value,
      mode,
      caseSensitive,
      only,
      skip,
      kinds: kindsToSend(cfg.kind, ticked),
    };
    try {
      await control.start(req, running, (id) => {
        let s = emptyState(id);
        for (const e of early.current.get(id) ?? []) s = reduce(s, e);
        early.current.clear();
        setState(s);
        setSearched({ connId: cfg.id, name: cfg.name, database: db, schema: req.schema, kind: cfg.kind, filtered: !!(only.trim() || skip.trim()) });
      });
    } catch (e) {
      setError(toDbError(e));
      setState(null);
    } finally {
      setStarting(false);
    }
  };

  const stop = async () => {
    setStopping(true);
    await control.stop();
    setStopping(false);
  };

  const shut = () => {
    control.drop(running);
    close();
  };

  const open = (h: Hit) => {
    if (!searched) return;
    const tabs = useTabs.getState();
    const db = searched.database ?? "";
    if (h.kind === "column") tabs.openTable(searched.connId, { database: db, schema: h.schema ?? null, name: h.table }, { filter: h.filter });
    else if (h.kind === "field") tabs.openCollection(searched.connId, db, h.table, false, h.filter);
    else if (h.key !== undefined) tabs.openRedisKey(searched.connId, dbIndex(db), h.key);
  };

  return (
    <div className="flex h-full min-w-0 flex-col bg-sidebar text-sidebar-foreground" data-testid="find-panel">
      <div data-tauri-drag-region className="flex h-10 shrink-0 items-center gap-1.5 border-b border-border px-2.5">
        <SearchCode className="size-3.5 text-muted-foreground" />
        <span className="text-[13px] font-medium">{tr("find.title")}</span>
        <button
          onClick={shut}
          title={tr("find.close")}
          aria-label={tr("find.close")}
          className="ml-auto flex size-6 items-center justify-center rounded-md text-muted-foreground hover:bg-hover hover:text-foreground"
        >
          <X className="size-3.5" />
        </button>
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto px-3 py-2.5 text-[12.5px]">
        {!cfg ? (
          <p className="text-muted-foreground">{tr("find.noConnection")}</p>
        ) : (
          <>
            <div className="mb-2 flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
              <DbIcon kind={cfg.kind} className="size-3.5 shrink-0" />
              <span className="truncate font-medium">{cfg.name}</span>
              {cfg.kind !== "sqlite" && (dbList.length > 0 || database !== null) && (
                <label className="flex min-w-0 items-center gap-1 text-[12px] text-muted-foreground">
                  {tr("find.database")}
                  <select
                    className="max-w-[12rem] rounded-md border border-border bg-background px-1.5 py-0.5 text-[12px] text-foreground"
                    value={database ?? ""}
                    disabled={running}
                    onChange={(e) => {
                      setDatabase(e.target.value || null);
                      setSchema(null);
                    }}
                  >
                    {database === null && <option value="">—</option>}
                    {!dbList.includes(database ?? "") && database !== null && <option value={database}>{database}</option>}
                    {dbList.map((d) => (
                      <option key={d} value={d}>
                        {d}
                      </option>
                    ))}
                  </select>
                </label>
              )}
            </div>
            {kind === "postgres" && schema && (
              <div className="mb-2 flex items-center gap-2 text-[12px] text-muted-foreground">
                <span>{tr("find.schemaOnly", { schema })}</span>
                <button className="text-primary hover:underline disabled:opacity-50" disabled={running} onClick={() => setSchema(null)}>
                  {tr("find.widen")}
                </button>
              </div>
            )}
            <Input
              ref={valueRef}
              autoFocus
              value={value}
              placeholder={tr("find.valuePlaceholder")}
              onChange={(e) => setValue(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && !e.nativeEvent.isComposing) {
                  e.preventDefault();
                  void start();
                }
              }}
              data-testid="find-value"
            />
            <div className="mt-2 flex flex-wrap items-center gap-2">
              <div role="radiogroup" className="flex rounded-md border border-border p-0.5">
                {(["exact", "contains"] as Mode[]).map((m) => (
                  <button
                    key={m}
                    role="radio"
                    aria-checked={mode === m}
                    onClick={() => setMode(m)}
                    className={cn("rounded-[4px] px-2 py-0.5 text-[12px]", mode === m ? "bg-active text-foreground" : "text-muted-foreground hover:text-foreground")}
                  >
                    {m === "exact" ? tr("find.exact") : tr("find.contains")}
                  </button>
                ))}
              </div>
              <label className="flex items-center gap-1.5 text-[12px]">
                <input type="checkbox" className="accent-primary" checked={caseSensitive} onChange={(e) => setCaseSensitive(e.target.checked)} />
                {tr("find.caseSensitive")}
              </label>
            </div>
            {kindsFor(cfg.kind).length > 0 && (
              <div className="mt-2">
                <div className="mb-1 text-[11.5px] text-muted-foreground">{tr("find.kinds")}</div>
                <div className="flex flex-wrap gap-x-3 gap-y-1">
                  {kindsFor(cfg.kind).map((k) => {
                    const why = kindBlocked(k, cfg.kind, value, mode);
                    return (
                      <label key={k} title={why ?? undefined} className={cn("flex items-center gap-1 text-[12px]", why && "text-faint-foreground")}>
                        <input
                          type="checkbox"
                          className="accent-primary"
                          disabled={!!why}
                          checked={ticked.has(k) && !why}
                          onChange={(e) =>
                            setTicked((t) => {
                              const n = new Set(t);
                              if (e.target.checked) n.add(k);
                              else n.delete(k);
                              return n;
                            })
                          }
                        />
                        {KIND_LABEL(k, cfg.kind)}
                      </label>
                    );
                  })}
                </div>
              </div>
            )}
            {cfg.kind !== "redis" && (
              <div className="mt-2 grid grid-cols-[auto_1fr] items-center gap-x-2 gap-y-1 text-[12px]">
                <span className="text-muted-foreground">{tr("find.only")}</span>
                <Input className="h-6 text-[12px]" value={only} onChange={(e) => setOnly(e.target.value)} placeholder={tr("find.onlyPlaceholder")} />
                <span className="text-muted-foreground">{tr("find.skip")}</span>
                <Input className="h-6 text-[12px]" value={skip} onChange={(e) => setSkip(e.target.value)} placeholder={tr("find.skipPlaceholder")} />
                <span />
                <span className="text-[11px] text-faint-foreground">{tr("find.tablesHint")}</span>
              </div>
            )}
            <div className="mt-2.5 flex items-center gap-2">
              {running ? (
                <Button key="stop" variant="secondary" size="sm" disabled={stopping} onClick={() => void stop()}>
                  <Square />
                  {stopping ? tr("find.stopping") : tr("find.stop")}
                </Button>
              ) : (
                <Button key="start" size="sm" hold={startHold} disabled={!!blocked || starting} onClick={() => void start()}>
                  {starting ? <Loader2 className="animate-spin" /> : <Play />}
                  {state ? tr("find.again") : tr("find.start")}
                </Button>
              )}
              {!running && blocked && (
                <span className="min-w-0 text-[11.5px] text-muted-foreground" data-testid="find-blocked">
                  {blocked}
                </span>
              )}
            </div>
            {error && (
              <div className="mt-2 flex items-start gap-1.5 text-[12px] text-destructive">
                <AlertCircle className="mt-px size-3.5 shrink-0" />
                <span>{error.message}</span>
              </div>
            )}
            {state && searched && <Results state={state} searched={searched} onOpen={open} />}
            <p className="mt-3 text-[11px] leading-relaxed text-faint-foreground">{tr("find.privacy")}</p>
          </>
        )}
      </div>
    </div>
  );
}

/** "测试库 · shop": the place the results came from. */
export function whereSearched(s: Searched): string {
  const db = s.kind === "sqlite" || !s.database ? null : s.schema ? `${s.database}.${s.schema}` : s.database;
  return db ? `${s.name} · ${db}` : s.name;
}

export function Results({ state, searched, onOpen }: { state: FindState; searched: Searched; onOpen: (h: Hit) => void }) {
  const kind = searched.kind;
  const mongo = kind === "mongodb";
  const redis = kind === "redis";
  const [skippedOpen, setSkippedOpen] = useState(false);
  const groups = useMemo(() => {
    const m = new Map<string, Hit[]>();
    for (const h of state.hits.slice(0, MAX_LISTED)) {
      const g = redis ? h.kind : h.schema ? `${h.schema}.${h.table}` : h.table;
      const list = m.get(g) ?? [];
      list.push(h);
      m.set(g, list);
    }
    return [...m.entries()];
  }, [state.hits, redis]);
  const line = conclusion(state, kind);
  const nothing = nothingToSearch(state, searched.filtered);
  const running = !state.ended;
  const pct = state.total > 0 ? Math.round((100 * state.done) / state.total) : 0;
  const s = state.sampled;

  return (
    <div className="mt-3 flex flex-col gap-2 border-t border-border pt-2.5" data-testid="find-results">
      {/* Whose results these are: they stay when the form moves to another connection. */}
      <div className="flex min-w-0 items-center gap-1.5 text-[12px] font-medium" data-testid="find-where">
        <DbIcon kind={kind} className="size-3 shrink-0" />
        <span className="truncate" title={whereSearched(searched)}>
          {tr("find.resultsOf", { where: whereSearched(searched) })}
        </span>
      </div>
      {state.planned && state.total > 0 && (
        <div>
          <div className="flex items-center gap-2 text-[12px] text-muted-foreground">
            {running && <Loader2 className="size-3 animate-spin" />}
            <span>{redis ? null : progressText(state, mongo)}</span>
          </div>
          <div className="mt-1 h-1 overflow-hidden rounded-full bg-active">
            <div className="h-full bg-primary transition-[width]" style={{ width: `${pct}%` }} />
          </div>
          {running && state.current.length > 0 && (
            <div className="mt-1 truncate text-[11.5px] text-faint-foreground">
              {state.current
                .map((t) => (redis ? (t === "keyNames" ? tr("find.checkingNames") : tr("find.checkingValues")) : tr("find.checking", { table: t })))
                .join(" · ")}
            </div>
          )}
        </div>
      )}
      {!state.planned && running && (
        <div className="flex items-center gap-2 text-[12px] text-muted-foreground">
          <Loader2 className="size-3 animate-spin" />
        </div>
      )}
      {state.error && (
        <div className="flex items-start gap-1.5 text-[12px] text-destructive">
          <AlertCircle className="mt-px size-3.5 shrink-0" />
          <span>
            {state.error.message}
            {state.error.code ? ` (${state.error.code})` : ""}
          </span>
        </div>
      )}
      {nothing && <p className="text-[12.5px]">{nothing}</p>}
      {line && (
        <p className={cn("text-[12.5px] font-medium", state.unsearched.length > 0 && "text-warning")} data-testid="find-conclusion">
          {line}
        </p>
      )}
      {groups.length > 0 && (
        <ul className="flex flex-col gap-1.5">
          {groups.map(([g, hits]) => (
            <li key={g}>
              <div className="flex items-center gap-1 truncate text-[12px] font-medium" title={g}>
                {redis ? <KeyRound className="size-3 shrink-0" /> : mongo ? <Braces className="size-3 shrink-0" /> : <Table2 className="size-3 shrink-0" />}
                <span className="truncate">{redis ? (g === "keyName" ? tr("find.keyNames") : tr("find.keyValues")) : g}</span>
              </div>
              <ul className="mt-0.5 flex flex-col">
                {hits.map((h, i) => (
                  <li key={`${h.column}\u0000${h.table}\u0000${i}`}>
                    <button
                      onClick={() => onOpen(h)}
                      title={redis ? tr("find.openHintKey") : mongo ? tr("find.openHintCollection") : tr("find.openHint")}
                      className="flex w-full min-w-0 items-center gap-2 rounded-md px-1.5 py-0.5 text-left hover:bg-hover"
                    >
                      <span className={cn("min-w-0 flex-1 truncate", redis && "font-mono text-[11.5px]")}>{redis ? h.table : h.column}</span>
                      {!redis && <span className="shrink-0 text-[11.5px] text-muted-foreground tabular-nums">{countText(h.count, mongo)}</span>}
                    </button>
                  </li>
                ))}
              </ul>
            </li>
          ))}
        </ul>
      )}
      {state.hits.length > MAX_LISTED && <p className="text-[11.5px] text-muted-foreground">{formatCount(state.hits.length - MAX_LISTED)} …</p>}
      {redis && s?.namesMatched !== undefined && s.namesMatched > 500 && (
        <p className="text-[11.5px] text-muted-foreground">{tr("find.keyNamesMore", { count: formatCount(s.namesMatched) })}</p>
      )}
      {state.unsearched.length > 0 && (
        <div>
          <div className="text-[12px] font-medium text-warning">
            {tr(mongo ? "find.unsearchedHeadingCollections" : "find.unsearchedHeading", { count: state.unsearched.length })}
          </div>
          <ul className="mt-0.5 flex flex-col gap-0.5">
            {state.unsearched.slice(0, 500).map((u, i) => (
              <li key={i} className="flex min-w-0 gap-2 text-[12px]">
                <span className="min-w-0 flex-1 truncate" title={u.schema ? `${u.schema}.${u.table}` : u.table}>
                  {redis ? (u.table === "keyNames" ? tr("find.keyNames") : tr("find.keyValues")) : u.schema ? `${u.schema}.${u.table}` : u.table}
                </span>
                <span className="shrink-0 text-muted-foreground">{whyText(u)}</span>
              </li>
            ))}
          </ul>
        </div>
      )}
      {state.ended && state.withoutColumns > 0 && state.total > 0 && (
        <p className="text-[11.5px] text-muted-foreground">{tr("find.withoutColumns", { count: state.withoutColumns })}</p>
      )}
      {state.skipped.length > 0 && (
        <div>
          <button className="flex items-center gap-1 text-[12px] text-muted-foreground hover:text-foreground" onClick={() => setSkippedOpen((o) => !o)}>
            {skippedOpen ? <ChevronDown className="size-3" /> : <ChevronRight className="size-3" />}
            {tr("find.skippedHeading", { count: state.skipped.length + state.skippedMore })}
          </button>
          {skippedOpen && (
            <ul className="mt-0.5 flex flex-col gap-0.5 pl-4 text-[11.5px] text-muted-foreground">
              {state.skipped.map((c, i) => (
                <li key={i} className="truncate">
                  {c.schema ? `${c.schema}.` : ""}
                  {c.table}.{c.column} <span className="text-faint-foreground">{c.typeName}</span>
                </li>
              ))}
              {state.skippedMore > 0 && <li>{tr("find.skippedMore", { count: state.skippedMore })}</li>}
            </ul>
          )}
        </div>
      )}
      {mongo && s && state.ended && (
        <p className="text-[11.5px] text-muted-foreground">
          {tr("find.sampledMongo", { docs: s.docsPerCollection ?? 200 })}
          {s.pathsLeftOut ? ` ${tr("find.sampledMongoLeftOut", { count: s.pathsLeftOut })}` : ""}
          {s.valuesCut ? ` ${tr("find.sampledMongoCut")}` : ""}
        </p>
      )}
      {redis && s && state.ended && (
        <p className="text-[11.5px] text-muted-foreground">
          {s.namesComplete === false ? tr("find.sampledRedisNamesCut") : s.namesComplete ? tr("find.sampledRedisNames") : ""}
          {s.keysSampled !== undefined
            ? ` ${
                s.keysTotal !== undefined
                  ? tr("find.sampledRedisValues", { sampled: s.keysSampled, total: formatCount(s.keysTotal), items: s.itemsPerKey ?? 100 })
                  : tr("find.sampledRedisValuesNoTotal", { sampled: s.keysSampled, items: s.itemsPerKey ?? 100 })
              }`
            : ""}
          {s.keysTooBig ? ` ${tr("find.sampledRedisTooBig", { count: s.keysTooBig })}` : ""}
          {s.keysCut ? ` ${tr("find.sampledRedisKeysCut", { count: s.keysCut })}` : ""}
          {s.valuesCut ? ` ${tr("find.sampledRedisCut")}` : ""}
        </p>
      )}
    </div>
  );
}
