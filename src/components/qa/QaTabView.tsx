// 问答 (1.14.0): one tab per connection. A question in one sentence → a one-line conclusion
// (filled in here from the AI's pattern; never sent back to the AI) → the result as a table or
// chart → 「我是这样理解的」 (each item can be changed, then asked again) → 「怎么查的」 (folded:
// copy, open in a query tab, change and run again). Follow-ups show what they follow; 新问题
// starts over. Writes are never run here: they open in a query tab, where the usual checks,
// production confirmation and the backup before the change apply. Loaded on demand.
import { ArrowUp, BookOpen, ChevronDown, ChevronRight, Copy, CornerDownRight, Eye, History, Info, Loader2, MessageSquarePlus, Pencil, Play, RotateCcw, Settings2, Sparkles, Square, SquareTerminal, Terminal, Trash2, TriangleAlert, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { ChartToggle, LazyChart } from "@/components/chart/lazy";
import { DbIcon } from "@/components/connection/DbIcon";
import { ResultGrid } from "@/components/grid/ResultGrid";
import { Button } from "@/components/ui/button";
import { useHoldAfterRun } from "@/hooks/useClickHold";
import { confirmAction } from "@/components/ui/confirm";
import { Dialog, DialogContent, DialogFooter, DialogHeader } from "@/components/ui/dialog";
import { locale, tr } from "@/i18n";
import { aiApi } from "@/lib/ai";
import { isNotKept, NOT_KEPT, shownKept } from "@/lib/notKept";
import { toDbError } from "@/lib/api";
import { classify } from "@/lib/plain/classify";
import { PlainBox, PlainLine, usePlainMode } from "@/components/novice/PlainError";
import { RelatedTerms } from "@/components/novice/Term";
import type { ChartSpec, ChartState } from "@/lib/chart/data";
import { EMPTY_SPEC } from "@/lib/chart/data";
import { writeText } from "@/lib/clipboard";
import {
  type Assumption,
  type ConnQaInfo,
  type Correction,
  type Estimate,
  type HistoryEntry,
  type NoteMode,
  type OverviewSaved,
  type Outcome,
  type QaAsked,
  type QaOverview,
  type QaRunOut,
  type QaSettings,
  type QaSummary,
  type TableLine,
  type WritePreview,
  qaApi,
  threadOf,
  turnsFor,
} from "@/lib/qa";
import { fillSummary, formatNum } from "@/lib/qaSummary";
import type { ConnectionConfig, DbKind, QueryResult } from "@/lib/types";
import { lineEnds } from "@/lib/sql";
import { cn, uid } from "@/lib/utils";
import { saveDialog } from "@/lib/saveDialog";
import { type ConnectionsState, useConnections, visibleDatabases } from "@/stores/connections";
import { type QaTab, placeNow, useTabs } from "@/stores/tabs";
import { type Place, UNKNOWN_PLACE } from "@/lib/place";
import { useUi } from "@/stores/ui";

/** One question in the tab. */
export interface Card {
  id: string;
  at: number;
  question: string;
  database: string | null;
  /** Where the connection led when it was asked; none for one from the history. */
  place?: Place;
  parent: string | null;
  parentQuestion: string | null;
  /** Asked again after the understanding was changed. */
  corrected: boolean;
  phase: "asking" | "answered" | "running" | "done";
  requestId: string | null;
  asked: QaAsked | null;
  assumptions: Assumption[];
  sql: string;
  editedSql: boolean;
  /** The pattern of the conclusion (the AI's), filled in locally. */
  summary: string;
  emptySummary: string;
  run: QaRunOut | null;
  outcome: Outcome;
  error: string | null;
  /** The error's code: `AI_…` is on the AI's side (no query ran). */
  errorCode?: string | null;
  /** The error's structured details (SQLite's extended code…), for the plain explanation. */
  errorData?: Record<string, unknown> | null;
  estimate: Estimate | null;
  aiMs: number | null;
  /** Reopened from the history: no result until run again. */
  fromHistory: boolean;
  view: ChartState;
  /** Why it waits for 「运行」 (the backend's reason: environment, a function of the database…). */
  confirmReason?: string | null;
  /** A write: what the app itself sees it change, and about how many rows. */
  write?: WritePreview | null;
  writeLoading?: boolean;
  /** 1.17.0: kept without its SQL (it held a password that couldn't be hidden exactly). */
  sqlNotKept?: boolean;
}

/**
 * Requests started from a view: all cancelled when it goes away (the 问答 tab closed), so a
 * query doesn't run on until its time limit.
 */
export function useInflight() {
  const ids = useRef(new Set<string>());
  useEffect(() => {
    const set = ids.current;
    return () => {
      for (const id of set) void qaApi.cancel(id).catch(() => {});
      set.clear();
    };
  }, []);
  return useMemo(
    () => ({
      async track<T>(id: string, p: () => Promise<T>): Promise<T> {
        ids.current.add(id);
        try {
          return await p();
        } finally {
          ids.current.delete(id);
        }
      },
    }),
    [],
  );
}

/** The statement's operation in plain words. */
export { lineEnds };

export function writeOpText(op: string): string {
  const o = op.toLowerCase();
  if (o.startsWith("delete") || o === "findoneanddelete") return tr("qa.writeOpDelete");
  if (o.startsWith("update") || o === "merge" || o === "replaceone" || o === "findoneandupdate" || o === "findoneandreplace" || o === "bulkwrite") return tr("qa.writeOpUpdate");
  if (o.startsWith("insert") || o === "replace") return tr("qa.writeOpInsert");
  if (o === "drop" || o === "dropdatabase") return tr("qa.writeOpDrop");
  if (o === "truncate") return tr("qa.writeOpTruncate");
  if (o === "alter" || o === "create" || o === "rename") return tr("qa.writeOpAlter");
  return tr("qa.writeOpOther", { op: op || "?" });
}

const EMPTY_VIEW: ChartState = { show: false, spec: null };

function newCard(question: string, database: string | null, parent: Card | HistoryEntry | null, corrected = false): Card {
  return {
    id: uid(),
    at: Date.now(),
    question,
    database,
    parent: parent?.id ?? null,
    parentQuestion: parent?.question ?? null,
    corrected,
    phase: "asking",
    requestId: uid(),
    asked: null,
    assumptions: [],
    sql: "",
    editedSql: false,
    summary: "",
    emptySummary: "",
    run: null,
    outcome: "pending",
    error: null,
    estimate: null,
    aiMs: null,
    fromHistory: false,
    view: EMPTY_VIEW,
  };
}

function fromEntry(e: HistoryEntry, parentQuestion: string | null): Card {
  return {
    id: e.id,
    at: e.at,
    question: e.question,
    database: e.database ?? null,
    parent: e.parent ?? null,
    parentQuestion,
    corrected: false,
    phase: "done",
    requestId: null,
    asked: null,
    assumptions: e.assumptions,
    // Not kept: no SQL to show, copy, open or run again.
    sql: isNotKept(e.sql) ? "" : e.sql,
    sqlNotKept: isNotKept(e.sql),
    editedSql: !!e.editedSql,
    summary: e.summary,
    emptySummary: e.emptySummary,
    run: null,
    outcome: e.outcome,
    error: null,
    estimate: null,
    aiMs: e.aiMs ?? null,
    fromHistory: true,
    view: EMPTY_VIEW,
    writeLoading: e.outcome === "write" && !!e.sql.trim(),
  };
}

/** What is kept of a card: no result values, no filled-in conclusion. */
export function toEntry(c: Card): HistoryEntry {
  const chart = c.asked?.answer.chart;
  return {
    id: c.id,
    at: c.at,
    database: c.database ?? undefined,
    question: c.question,
    assumptions: c.assumptions,
    sql: c.sqlNotKept && !c.sql ? NOT_KEPT : c.sql,
    editedSql: c.editedSql || undefined,
    summary: c.summary,
    emptySummary: c.emptySummary,
    shape: c.asked?.answer.shape ?? "table",
    chart: chart && chart.type !== "none" ? chart : undefined,
    parent: c.parent ?? undefined,
    outcome: c.outcome,
    rows: c.run ? c.run.rows.length : undefined,
    aiMs: c.aiMs ?? undefined,
    queryMs: c.run ? Math.round(c.run.elapsedMs) : undefined,
    lang: locale(),
  };
}

/** The AI's chart suggestion as a chart spec, when its columns are in the result. */
function hintSpec(c: Card): ChartSpec | null {
  const h = c.asked?.answer.chart;
  if (!h || h.type === "none" || !c.run) return null;
  const names = new Set(c.run.columns.map((x) => x.name));
  if (!names.has(h.x) || h.y.length === 0 || !h.y.every((y) => names.has(y))) return null;
  return { ...EMPTY_SPEC, type: h.type, x: h.x, y: h.y };
}

function asResult(r: QaRunOut): QueryResult {
  return { columns: r.columns, rows: r.rows, hasMore: false, rowsAffected: null, isQuery: true, elapsedMs: r.elapsedMs, capped: r.truncated };
}

function seconds(ms: number): string {
  return ms < 1000 ? tr("qa.ms", { ms: Math.round(ms) }) : tr("qa.seconds", { seconds: (ms / 1000).toFixed(1) });
}

/**
 * Each 问答 tab's cards and database, kept outside the view: switching the interface language
 * mounts the whole app again (main.tsx), and the settings page promises open tabs stay.
 * Dropped when the tab is closed.
 */
const kept = new Map<string, { cards: Card[]; database: string | null }>();

/**
 * The cards as they come back after the view was mounted again: a question or query that was
 * on its way was stopped with the old view (its requests are cancelled then), so it shows as
 * stopped, with 「重新运行」 / 「重新问」.
 */
export function restoredCards(cards: Card[]): Card[] {
  return cards.map((c) => (c.phase === "asking" || c.phase === "running" ? { ...c, phase: "done", requestId: null, outcome: "cancelled", writeLoading: false } : c));
}

/**
 * The database a tab asks about, and the choices of its 「库」 picker. Chosen in the tab, else
 * the sidebar's default, else the connection's own database (the backend does the same). The
 * choices are the sidebar's: system databases (Mongo's admin / config / local…) only when
 * shown there.
 */
export function qaDatabase(
  cfg: ConnectionConfig | null,
  chosen: string | null,
  sidebarDefault: string | null,
  databases: string[] | undefined,
  appInfo: ConnectionsState["appInfo"],
): { db: string | null; choices: string[] } {
  const kind = cfg?.kind ?? null;
  if (!cfg || kind === "sqlite") return { db: chosen, choices: [] };
  const db = chosen ?? sidebarDefault ?? (cfg.database || null);
  if (kind !== "postgres" && kind !== "mysql" && kind !== "mongodb") return { db, choices: [] };
  const listed = visibleDatabases({ databases: { [cfg.id]: databases ?? [] }, appInfo }, cfg);
  return { db, choices: db && !listed.includes(db) ? [db, ...listed] : listed };
}

export default function QaTabView({ tab, active }: { tab: QaTab; active: boolean }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const databases = useConnections((s) => s.databases[tab.connId]);
  const appInfo = useConnections((s) => s.appInfo);
  const connState = useConnections((s) => s.status[tab.connId]?.state);
  const patchTab = useTabs((s) => s.patchTab);
  const [info, setInfo] = useState<ConnQaInfo | null>(null);
  const [infoError, setInfoError] = useState<string | null>(null);
  const [cards, setCards] = useState<Card[]>(() => restoredCards(kept.get(tab.id)?.cards ?? []));
  const [history, setHistory] = useState<HistoryEntry[]>([]);
  const [showHistory, setShowHistory] = useState(false);
  const [showSettings, setShowSettings] = useState(false);
  const [overview, setOverview] = useState(false);
  const [input, setInput] = useState("");
  const [followUp, setFollowUp] = useState<Card | null>(null);
  const [database, setDatabase] = useState<string | null>(() => (kept.has(tab.id) ? (kept.get(tab.id)?.database ?? null) : tab.database));
  useEffect(() => {
    kept.set(tab.id, { cards, database });
  }, [tab.id, cards, database]);
  useEffect(
    () => () => {
      // Closed (not just mounted again for a new language): forget it.
      if (!useTabs.getState().tabs.some((t) => t.id === tab.id)) kept.delete(tab.id);
    },
    [tab.id],
  );
  const cardsRef = useRef(cards);
  cardsRef.current = cards;
  const bottom = useRef<HTMLDivElement>(null);
  const inflight = useInflight();
  const kind: DbKind | null = cfg?.kind ?? null;
  const pickDb = kind === "postgres" || kind === "mysql" || kind === "mongodb";
  // A connection never expanded in the sidebar has no list yet; its own
  // database is then the one asked about (as the backend does).
  const { db, choices: dbChoices } = qaDatabase(cfg ?? null, database, useConnections.getState().defaultDatabase(tab.connId), databases, appInfo);
  const [needDb, setNeedDb] = useState(false);
  const [narrowing, setNarrowing] = useState(false);
  const questionBox = useRef<HTMLTextAreaElement>(null);
  const dbSelect = useRef<HTMLSelectElement>(null);

  // No database to ask about: load the list as the sidebar does, so one can be chosen.
  // Once: a failed connection is shown in the sidebar and isn't tried again and again.
  const listTried = useRef(false);
  useEffect(() => {
    if (!active || !pickDb || db || databases !== undefined || connState === "connecting" || connState === "connected" || listTried.current) return;
    listTried.current = true;
    void useConnections.getState().connect(tab.connId);
  }, [active, pickDb, db, databases, connState, tab.connId]);

  const loadInfo = useCallback(() => {
    qaApi.conn(tab.connId).then(
      (v) => {
        setInfo(v);
        setInfoError(null);
      },
      (e) => setInfoError(toDbError(e).message),
    );
  }, [tab.connId]);
  const loadHistory = useCallback(() => {
    qaApi.history(tab.connId).then(setHistory, () => setHistory([]));
  }, [tab.connId]);

  useEffect(() => {
    if (!active) return;
    loadInfo();
    loadHistory();
  }, [active, loadInfo, loadHistory]);

  // The connection's environment changed (production ↔ test): the badge, the texts and the
  // settings follow at once; the backend already decides by the new one.
  const environment = cfg?.environment;
  const seenEnv = useRef(environment);
  useEffect(() => {
    if (seenEnv.current === environment) return;
    seenEnv.current = environment;
    loadInfo();
  }, [environment, loadInfo]);

  // A question passed in (⌘K, the connection page): put it in the box.
  useEffect(() => {
    if (tab.prefill) setInput(tab.prefill);
  }, [tab.prefill, tab.prefillNonce]);

  const busy = cards.some((c) => c.phase === "asking" || c.phase === "running");
  useEffect(() => {
    patchTab(tab.id, { busy, status: null });
  }, [busy, tab.id, patchTab]);

  useEffect(() => {
    bottom.current?.scrollIntoView?.({ block: "end" });
  }, [cards.length]);

  const current = (id: string) => cardsRef.current.find((c) => c.id === id) ?? null;
  // Through the ref, so what follows an `await` sees the change before React renders it.
  const setAll = (cs: Card[]) => {
    cardsRef.current = cs;
    setCards(cs);
  };
  const update = (id: string, patch: Partial<Card> | ((c: Card) => Partial<Card>)) =>
    setAll(cardsRef.current.map((c) => (c.id === id ? { ...c, ...(typeof patch === "function" ? patch(c) : patch) } : c)));

  const save = (id: string) => {
    const c = current(id);
    if (!c) return;
    void qaApi.putHistory(tab.connId, toEntry(c)).then(loadHistory, () => {});
  };

  /** `confirmed`: the owner clicked 「运行」; without it the backend decides again whether it may run on its own. */
  const run = async (id: string, force: boolean, confirmed: boolean) => {
    const c = current(id);
    if (!c || !c.sql.trim()) return;
    const requestId = uid();
    update(id, { phase: "running", requestId, error: null, errorCode: null, estimate: null, run: null, outcome: "pending", confirmReason: null });
    try {
      const out = await inflight.track(requestId, () => qaApi.run(requestId, { connId: tab.connId, database: c.database, sql: c.sql, question: c.question, force, confirmed }));
      update(id, (x) => {
        const spec = hintSpec({ ...x, run: out });
        // The AI's chart is ready behind 图表; trends open on it.
        return { phase: "done", requestId: null, run: out, outcome: out.rows.length ? "ok" : "empty", view: spec ? { show: x.asked?.answer.shape === "trend", spec } : EMPTY_VIEW };
      });
    } catch (err) {
      const e = toDbError(err);
      if (e.code === "QA_CONFIRM") {
        // Not run: it waits for 「运行」, with the reason (the environment changed, a function of the database…).
        update(id, { phase: "answered", requestId: null, outcome: "pending", confirmReason: e.message });
        loadInfo();
        return;
      }
      const outcome: Outcome = e.code === "QA_SLOW" ? "slow" : e.code === "QA_TIMEOUT" ? "timeout" : e.code === "QA_CANCELLED" ? "cancelled" : "error";
      update(id, { phase: "done", requestId: null, outcome, error: e.message, errorCode: e.code ?? null, errorData: e.data ?? null, estimate: e.code === "QA_SLOW" ? ((e.data as Estimate | undefined) ?? null) : null });
    }
    save(id);
  };

  const ask = async (question: string, parent: Card | HistoryEntry | null, corrections: Correction[] = [], chain = false) => {
    const q = question.trim();
    if (!q || !info) return;
    const card = { ...newCard(q, db, parent, corrections.length > 0), place: placeNow(tab.connId) };
    setAll([...cardsRef.current, card]);
    // A follow-up typed in the box moves the thread on: the next one follows this card.
    if (chain) setFollowUp(card);
    const turns = turnsFor([...history, ...cardsRef.current.map(toEntry)], parent?.id ?? null);
    try {
      const rid = card.requestId ?? uid();
      const asked = await inflight.track(rid, () => qaApi.ask(rid, { connId: tab.connId, database: db, question: q, history: turns, corrections }));
      const a = asked.answer;
      const outcome: Outcome = !a.understood || !a.sql.trim() ? "notUnderstood" : asked.decision === "write" ? "write" : "pending";
      update(card.id, {
        phase: asked.decision === "auto" ? "running" : "answered",
        requestId: null,
        asked,
        aiMs: asked.aiMs,
        assumptions: a.assumptions.map((text) => ({ text })),
        sql: a.sql,
        summary: a.summary,
        emptySummary: a.emptySummary,
        outcome,
        writeLoading: outcome === "write",
      });
      if (asked.decision === "auto") {
        await run(card.id, false, false);
        return;
      }
      if (outcome === "write") {
        // What it would change, read locally, and about how many rows (not run).
        const pid = uid();
        inflight
          .track(pid, () => qaApi.writePreview(pid, { connId: tab.connId, database: db, sql: a.sql }))
          .then(
            (write) => update(card.id, { write, writeLoading: false }),
            () => update(card.id, { write: null, writeLoading: false }),
          );
      }
    } catch (err) {
      const e = toDbError(err);
      update(card.id, { phase: "done", requestId: null, outcome: e.code === "QA_CANCELLED" ? "cancelled" : "error", error: e.message, errorCode: e.code ?? null, errorData: e.data ?? null });
    }
    save(card.id);
  };

  const submit = () => {
    if (busy || !input.trim()) return;
    if (pickDb && !db) {
      // Not an error of the query: say where to choose, and go there.
      setNeedDb(true);
      dbSelect.current?.focus();
      return;
    }
    const parent = followUp;
    setInput("");
    setNarrowing(false);
    void ask(input, parent, [], parent !== null);
  };

  const cancel = (c: Card) => {
    if (c.requestId) void qaApi.cancel(c.requestId);
  };

  const forceRun = async (c: Card) => {
    // The environment may have changed since the tab opened: read it again before asking.
    let now = info;
    try {
      now = await qaApi.conn(tab.connId);
      setInfo(now);
    } catch {
      // Keep what was there; the backend checks again anyway.
    }
    if (now?.production) {
      const ok = await confirmAction({ title: tr("qa.slowProdTitle"), message: tr("qa.slowProdMessage"), confirmLabel: tr("qa.runAnyway"), tone: "prod" });
      if (!ok) return;
    }
    void run(c.id, true, true);
  };

  const openInQuery = (c: Card) => {
    useTabs.getState().newQuery({ connId: tab.connId, database: kind === "sqlite" ? null : c.database, sql: c.sql, from: c.place ?? UNKNOWN_PLACE });
  };

  const reopen = (e: HistoryEntry) => {
    const thread = threadOf(history, e.id);
    const parentQ = (x: HistoryEntry) => history.find((h) => h.id === x.parent)?.question ?? null;
    setAll(thread.map((x) => fromEntry(x, parentQ(x))));
    setFollowUp(null);
    setShowHistory(false);
    // A write: what it changes, read locally again (the history keeps only the statement).
    for (const x of thread) {
      if (x.outcome !== "write" || !x.sql.trim()) continue;
      qaApi.writeScope(tab.connId, x.sql).then(
        (w) => update(x.id, { write: { ...w, rows: null, rowsUpper: false }, writeLoading: false }),
        () => update(x.id, { write: null, writeLoading: false }),
      );
    }
  };

  const parentOf = (c: Card) => (c.parent ? (cardsRef.current.find((x) => x.id === c.parent) ?? history.find((h) => h.id === c.parent) ?? null) : null);

  /** Ask the same question again in place of a card the AI gave nothing usable for (or that was stopped while asking). */
  const askAgain = (c: Card) => {
    // A question not kept (it held a password) has nothing to ask again.
    if (isNotKept(c.question)) return;
    setAll(cardsRef.current.filter((x) => x.id !== c.id));
    void ask(c.question, parentOf(c), c.assumptions.filter((a) => a.edited).map((a) => ({ text: a.text, edited: true })));
  };

  /** 「换个更小的范围」: a follow-up of this card, typed in the box. */
  const narrow = (c: Card) => {
    setFollowUp(c);
    setNarrowing(true);
    questionBox.current?.focus();
  };

  // Another database: a new conversation, but the question being typed stays (often
  // it was typed first, and the database asked for when sending it).
  const fresh = () => {
    setAll([]);
    setFollowUp(null);
  };

  if (!cfg) return null;
  const redis = kind === "redis";
  const noSource = info && !info.source;
  const sendOff = info && info.send === "none";
  const canAsk = !!info && !noSource && !sendOff && !redis;

  return (
    <div className={cn("flex h-full min-h-0 flex-col bg-background", !active && "hidden")}>
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border px-3 py-2">
        <DbIcon kind={cfg.kind} className="size-3.5" />
        <span className="text-[13px] font-medium">{cfg.name}</span>
        {info?.production && <span className="rounded bg-destructive/15 px-1.5 text-[11px] text-destructive">{tr("qa.production")}</span>}
        {dbChoices.length > 1 && (
          <label className="ml-2 flex items-center gap-1 text-[12px] text-muted-foreground">
            {tr("qa.database")}
            <select
              ref={dbSelect}
              className={cn("rounded-md border border-border bg-background px-1.5 py-0.5 text-[12px] text-foreground", needDb && !db && "ring-1 ring-warning")}
              value={db ?? ""}
              disabled={busy}
              onChange={(e) => {
                setDatabase(e.target.value || null);
                setNeedDb(false);
                fresh();
              }}
            >
              {!db && (
                <option value="" disabled>
                  {tr("qa.chooseDatabase")}
                </option>
              )}
              {dbChoices.map((d) => (
                <option key={d} value={d}>
                  {d}
                </option>
              ))}
            </select>
          </label>
        )}
        <div className="ml-auto flex items-center gap-1.5">
          {canAsk && (
            <Button variant="ghost" size="sm" onClick={() => setOverview(true)}>
              <BookOpen />
              {tr("qa.overviewButton")}
            </Button>
          )}
          <Button variant="ghost" size="sm" disabled={busy || cards.length === 0} onClick={fresh} title={tr("qa.newQuestionTitle")}>
            <MessageSquarePlus />
            {tr("qa.newQuestion")}
          </Button>
          <Button variant={showHistory ? "secondary" : "ghost"} size="sm" onClick={() => setShowHistory((v) => !v)}>
            <History />
            {tr("qa.history")}
          </Button>
          {!redis && (
            <Button variant="ghost" size="sm" onClick={() => setShowSettings(true)} title={tr("qa.settings")} aria-label={tr("qa.settings")}>
              <Settings2 />
            </Button>
          )}
        </div>
      </div>

      <div className="flex min-h-0 flex-1">
        <div className="flex min-h-0 min-w-0 flex-1 flex-col">
          <div className="selectable min-h-0 flex-1 space-y-3 overflow-auto px-4 py-3 text-[12.5px]">
            {infoError && <div className="rounded-md bg-destructive/10 px-2.5 py-1.5 text-destructive">{infoError}</div>}
            {redis ? (
              <RedisNotice connId={tab.connId} />
            ) : noSource ? (
              <SourceGuide info={info} onDone={loadInfo} />
            ) : sendOff ? (
              <SendOffNotice connId={tab.connId} />
            ) : cards.length === 0 ? (
              <Intro production={!!info?.production} autoRun={!!info?.autoRun} info={info} onPick={(q) => setInput(q)} />
            ) : null}
            {cards.map((c) => (
              <CardView
                key={c.id}
                card={c}
                info={info}
                kind={kind}
                isLast={c.id === cards[cards.length - 1]?.id}
                onRun={() => void run(c.id, false, true)}
                onForce={() => void forceRun(c)}
                onCancel={() => cancel(c)}
                onFollowUp={() => setFollowUp(c)}
                onOpenInQuery={() => openInQuery(c)}
                onView={(view) => update(c.id, { view })}
                onEditSql={(sql) => update(c.id, { sql, editedSql: true })}
                onReask={(assumptions) => {
                  if (isNotKept(c.question)) return;
                  update(c.id, { assumptions });
                  void ask(c.question, parentOf(c), assumptions.map((a) => ({ text: a.text, edited: !!a.edited })));
                }}
                onRetry={() => askAgain(c)}
                onNarrow={() => narrow(c)}
              />
            ))}
            <div ref={bottom} />
          </div>
          {canAsk && (
            <div className="shrink-0 border-t border-border px-3 py-2">
              {needDb && !db && (
                <div className="mb-1.5 text-[12px] text-warning" role="status">
                  {tr("qa.chooseDatabaseFirst")}
                </div>
              )}
              {followUp && (
                <div className="mb-1.5 flex items-center gap-1.5 text-[12px] text-muted-foreground">
                  <CornerDownRight className="size-3.5" />
                  <span className="truncate">{tr("qa.followingUp", { question: followUp.question })}</span>
                  <button className="opacity-70 hover:opacity-100" onClick={() => setFollowUp(null)} aria-label={tr("qa.stopFollowUp")} title={tr("qa.stopFollowUp")}>
                    <X className="size-3.5" />
                  </button>
                </div>
              )}
              <div className="flex items-end gap-2">
                <textarea
                  ref={questionBox}
                  className="max-h-40 min-h-[36px] flex-1 resize-none rounded-md border border-input-border bg-input px-2.5 py-2 text-[13px] outline-none focus:ring-1 focus:ring-ring"
                  rows={1}
                  maxLength={2000}
                  placeholder={followUp ? (narrowing ? tr("qa.narrowPlaceholder") : tr("qa.followUpPlaceholder")) : tr("qa.placeholder")}
                  value={input}
                  onChange={(e) => setInput(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
                      e.preventDefault();
                      submit();
                    }
                  }}
                />
                <Button size="sm" disabled={busy || !input.trim()} onClick={submit}>
                  <ArrowUp />
                  {tr("qa.ask")}
                </Button>
              </div>
            </div>
          )}
        </div>
        {showHistory && (
          <HistoryPanel
            entries={history}
            onOpen={reopen}
            onDelete={(id) => void qaApi.deleteHistory(tab.connId, id).then(loadHistory)}
            onClear={async () => {
              const ok = await confirmAction({ title: tr("qa.clearHistoryTitle"), message: tr("qa.clearHistoryMessage"), confirmLabel: tr("qa.clearHistory"), tone: "danger" });
              if (ok) await qaApi.deleteHistory(tab.connId, null).then(loadHistory);
            }}
            onClose={() => setShowHistory(false)}
          />
        )}
      </div>
      {showSettings && info && <SettingsDialog connId={tab.connId} info={info} onClose={() => { setShowSettings(false); loadInfo(); }} />}
      {overview && info && <OverviewDialog connId={tab.connId} connName={cfg.name} database={db} kind={kind} info={info} onClose={() => setOverview(false)} />}
    </div>
  );
}

// ---------------------------------------------------------------------------------------
// Pieces
// ---------------------------------------------------------------------------------------

/**
 * Who gets what is sent, by the connection's AI source and its 1.9.0 send level: 「不含数据」
 * only when no samples go.
 */
export function sendText(info: ConnQaInfo | null): string | null {
  if (!info?.source || info.send === "none") return null;
  const who =
    info.source === "claudeCode"
      ? tr("qa.sendClaudeCode")
      : info.source === "anthropic"
        ? tr("qa.sendAnthropic")
        : info.source === "openAi"
          ? info.providerHost
            ? tr("qa.sendOpenAi", { host: info.providerHost })
            : tr("qa.sendOpenAiNoHost")
          : null;
  if (!who) return null;
  return `${who}${tr("common.sentenceSep")}${info.send === "samples" ? tr("qa.sendSamples") : tr("qa.sendSchema")}`;
}

export function Intro({ production, autoRun, info, onPick }: { production: boolean; autoRun: boolean; info?: ConnQaInfo | null; onPick: (q: string) => void }) {
  const examples = [tr("qa.example1"), tr("qa.example2"), tr("qa.example3")];
  const send = sendText(info ?? null);
  return (
    <div className="mx-auto max-w-xl space-y-2 py-6 text-muted-foreground">
      <div className="text-[14px] font-medium text-foreground">{tr("qa.introTitle")}</div>
      <p>{tr("qa.intro")}</p>
      {send && <p>{send}</p>}
      <p>{autoRun ? tr("qa.introAutoRun") : production ? tr("qa.introProd") : tr("qa.introConfirm")}</p>
      <div className="flex flex-wrap gap-1.5 pt-1">
        {examples.map((q) => (
          <button key={q} className="rounded-full border border-border px-2.5 py-0.5 text-[12px] hover:bg-hover" onClick={() => onPick(q)}>
            {q}
          </button>
        ))}
      </div>
    </div>
  );
}

export function RedisNotice({ connId }: { connId: string }) {
  return (
    <div className="mx-auto max-w-xl space-y-2 py-6">
      <p className="text-muted-foreground">{tr("qa.redisReason")}</p>
      <Button size="sm" variant="secondary" onClick={() => useTabs.getState().newQuery({ connId })}>
        <Terminal />
        {tr("qa.openRedisConsole")}
      </Button>
    </div>
  );
}

export function SendOffNotice({ connId }: { connId: string }) {
  return (
    <div className="mx-auto max-w-xl space-y-2 py-6">
      <p className="text-muted-foreground">{tr("qa.sendOff")}</p>
      <Button size="sm" variant="secondary" onClick={() => useUi.getState().openEditConnection(connId, "ai")}>
        {tr("qa.openConnAi")}
      </Button>
    </div>
  );
}

/** First use without an AI source: Claude Code on this computer if there is one. */
export function SourceGuide({ info, onDone }: { info: ConnQaInfo | null; onDone: () => void }) {
  const [error, setError] = useState<string | null>(null);
  return (
    <div className="mx-auto max-w-xl space-y-2 py-6">
      <div className="text-[14px] font-medium">{tr("qa.sourceTitle")}</div>
      <p className="text-muted-foreground">
        {tr("qa.sourceIntro")}
        {info && info.send !== "none" && tr("common.sentenceSep") + (info.send === "samples" ? tr("qa.sendSamples") : tr("qa.sendSchema"))}
      </p>
      {info?.claudeFound ? (
        <>
          <p className="text-muted-foreground">{tr("qa.sourceClaudeFound")}</p>
          <div className="flex gap-2">
            <Button size="sm" onClick={() => void qaApi.useClaudeCode().then(onDone, (e) => setError(toDbError(e).message))}>
              <Sparkles />
              {tr("qa.useClaudeCode")}
            </Button>
            <Button size="sm" variant="ghost" onClick={() => useUi.getState().openSettings("ai")}>
              {tr("qa.otherSources")}
            </Button>
          </div>
        </>
      ) : (
        <>
          <p className="text-muted-foreground">{tr("qa.sourceNoClaude")}</p>
          <Button size="sm" variant="secondary" onClick={() => useUi.getState().openSettings("ai")}>
            {tr("qa.openAiSettings")}
          </Button>
        </>
      )}
      {error && <div className="text-destructive">{error}</div>}
    </div>
  );
}

/** Plain words for a slow-looking query. */
export function slowText(e: Estimate | null): string {
  if (!e) return tr("qa.slowUnknown");
  if (e.cartesian) return tr("qa.slowCartesian");
  if (e.fullScan) return tr("qa.slowFullScan", { rows: e.rows !== null ? formatNum(Math.round(e.rows)) : "?" });
  if (e.rows !== null && e.reason === "rows") return tr("qa.slowRows", { rows: formatNum(Math.round(e.rows)) });
  return tr("qa.slowCost", { cost: e.cost !== null ? formatNum(Math.round(e.cost)) : "?" });
}

export function CardView({
  card: c,
  info,
  kind,
  isLast,
  onRun,
  onForce,
  onCancel,
  onFollowUp,
  onOpenInQuery,
  onView,
  onEditSql,
  onReask,
  onRetry,
  onNarrow,
}: {
  card: Card;
  info: ConnQaInfo | null;
  kind: DbKind | null;
  isLast: boolean;
  onRun: () => void;
  onForce: () => void;
  onCancel: () => void;
  onFollowUp: () => void;
  onOpenInQuery: () => void;
  onView: (v: ChartState) => void;
  onEditSql: (sql: string) => void;
  onReask: (assumptions: Assumption[]) => void;
  onRetry: () => void;
  onNarrow: () => void;
}) {
  const [sent, setSent] = useState<string | null>(null);
  const [summary, setSummary] = useState<QaSummary | null>(null);
  const [summarizing, setSummarizing] = useState<string | null>(null);
  const [summaryError, setSummaryError] = useState<string | null>(null);
  const inflight = useInflight();
  const r = c.run;
  const conclusion = useMemo(() => {
    if (!r) return null;
    if (r.rows.length === 0) return c.emptySummary.trim() || tr("qa.emptyDefault");
    // Cut (row limit or 16 MB): not "found 17 rows" when there are more.
    return fillSummary(c.summary, r.columns, r.rows, r.truncated) ?? tr(r.truncated ? "qa.rowsShownFirst" : "qa.rowsFound", { count: r.rows.length });
  }, [r, c.summary, c.emptySummary]);
  const hiddenNames = r && info?.conn.aiSeesResults && !info.production ? r.columns.filter((_, i) => r.aiHidden[i]).map((x) => x.name) : [];
  // Text made of whole objects (MongoDB 8 with fields marked) shows as [已隐藏]: said why.
  const objectsAsText = !!r?.objectsAsText?.some(Boolean);
  // Why more than the marked columns stay from the AI: the backend's reasons (SQL), and a query
  // that makes a sensitive name (MongoDB), one line each under the hidden columns.
  const hiddenWhy = [...new Set([...(r?.aiHiddenWhy ?? []), ...(r?.allHidden === "madeName" ? [tr("qa.madeNameHidden")] : [])])];
  const shown = useMemo(() => (r ? asResult(r) : null), [r]);
  const gridResult = useMemo(() => {
    if (!shown || hiddenNames.length === 0 || !r) return shown;
    // The owner sees every value; columns whose values never go to the AI get a mark.
    return { ...shown, columns: shown.columns.map((col, i) => (r.aiHidden[i] ? { ...col, name: `${col.name} ⦸` } : col)) };
  }, [shown, hiddenNames.length, r]);
  const canSummarize = !!r && r.rows.length > 0 && !!info?.conn.aiSeesResults && !info.production;
  // A question not kept (it held a password, 1.17.0): there is nothing to ask again, so the
  // buttons that would ask it again aren't shown (running a kept query again still is).
  const lost = isNotKept(c.question);

  const summarize = async () => {
    if (!r) return;
    const id = uid();
    setSummarizing(id);
    setSummaryError(null);
    try {
      setSummary(await inflight.track(id, () => qaApi.summarize(id, r.runId)));
    } catch (e) {
      setSummaryError(toDbError(e).message);
    }
    setSummarizing(null);
  };

  return (
    <div className="rounded-lg border border-border bg-background">
      <div className="border-b border-border px-3 py-2">
        {c.parentQuestion && (
          <div className="mb-0.5 flex items-center gap-1 text-[11.5px] text-muted-foreground">
            <CornerDownRight className="size-3" />
            <span className="truncate">{tr("qa.followUpOf", { question: c.parentQuestion })}</span>
          </div>
        )}
        <div className="flex items-start gap-2">
          <div className="min-w-0 flex-1 text-[13px] font-medium">{shownKept(c.question)}</div>
          {c.corrected && <span className="shrink-0 text-[11px] text-muted-foreground">{tr("qa.askedAgain")}</span>}
          {c.fromHistory && <span className="shrink-0 text-[11px] text-muted-foreground">{tr("qa.fromHistory")}</span>}
        </div>
      </div>
      <div className="space-y-2 px-3 py-2">
        {c.phase === "asking" && (
          <Waiting text={tr("qa.thinking")} onCancel={onCancel} />
        )}
        {c.phase === "running" && <Waiting text={tr("qa.running")} onCancel={onCancel} />}
        {c.asked && !c.asked.answer.understood && <div className="text-muted-foreground">{c.asked.answer.explanation || tr("qa.notUnderstood")}</div>}

        {conclusion && <div className="text-[15px] font-semibold">{conclusion}</div>}
        {c.phase === "done" && c.outcome === "timeout" && (
          <div className="space-y-1.5">
            <Problem text={tr("qa.timeoutHelp", { error: c.error ?? "" })} />
            <div className="flex flex-wrap gap-1.5">
              <Button size="sm" variant="secondary" onClick={onNarrow}>
                <CornerDownRight />
                {tr("qa.narrow")}
              </Button>
              <Button size="sm" variant="ghost" onClick={onOpenInQuery}>
                <SquareTerminal />
                {tr("qa.openInQuery")}
              </Button>
            </div>
          </div>
        )}
        {c.phase === "done" && c.outcome === "error" && (isAiError(c.errorCode) ? <AiProblem card={c} onRetry={lost ? undefined : onRetry} /> : <DbProblem card={c} kind={kind} />)}
        {c.phase === "done" && c.outcome === "cancelled" && (
          <div className="flex items-center gap-2 text-muted-foreground">
            {tr("qa.cancelled")}
            {(c.sql.trim() || !lost) && (
              <Button size="sm" variant="secondary" onClick={c.sql.trim() ? onRun : onRetry}>
                <RotateCcw />
                {c.sql.trim() ? tr("qa.runAgain") : tr("qa.askAgain")}
              </Button>
            )}
          </div>
        )}
        {c.outcome === "slow" && c.phase === "done" && (
          <div className="space-y-1.5 rounded-md bg-warning/10 px-2.5 py-2 text-warning">
            <div>{tr("qa.slowTitle")}</div>
            <div className="text-[12px]">{slowText(c.estimate)}</div>
            <div className="flex gap-2">
              <Button size="sm" variant={info?.production ? "destructive" : "secondary"} onClick={onForce}>
                <Play />
                {tr("qa.runAnyway")}
              </Button>
            </div>
          </div>
        )}
        {c.outcome === "write" && (
          <div className="space-y-1.5 rounded-md bg-warning/10 px-2.5 py-2">
            <div className="flex items-center gap-1.5 text-warning">
              <TriangleAlert className="size-3.5" />
              {tr("qa.writeTitle")}
            </div>
            <WriteLocal card={c} />
            {c.asked?.refused && <div className="text-[12px]">{tr("qa.writeWhy", { why: c.asked.refused })}</div>}
            {c.asked?.answer.effect.trim() && (
              <div className="text-[12px] text-muted-foreground">
                <div>{tr("qa.writeAiSays", { effect: c.asked.answer.effect.trim() })}</div>
                <div>{tr("qa.writeLocalWins")}</div>
              </div>
            )}
            <div className="text-[12px] text-muted-foreground">{tr("qa.writeHelp")}</div>
            <Button size="sm" variant="secondary" onClick={onOpenInQuery}>
              <SquareTerminal />
              {tr("qa.openInQuery")}
            </Button>
          </div>
        )}
        {(c.phase === "answered" || (c.fromHistory && !r && c.phase === "done")) && c.outcome !== "write" && c.outcome !== "notUnderstood" && c.sql.trim() && (
          <div className="flex items-center gap-2">
            <span className="text-muted-foreground">{c.fromHistory ? tr("qa.reopenedHelp") : c.confirmReason ? c.confirmReason : info?.production ? tr("qa.confirmProd") : tr("qa.confirmOff")}</span>
            <Button size="sm" variant={info?.production ? "destructive" : "default"} onClick={onRun}>
              <Play />
              {c.fromHistory ? tr("qa.runAgain") : tr("qa.run")}
            </Button>
          </div>
        )}

        {r && r.rows.length > 0 && gridResult && shown && (
          <div className="space-y-1">
            <div className="flex items-center gap-2 text-[11.5px] text-muted-foreground">
              <ChartToggle show={c.view.show} onChange={(show) => onView({ ...c.view, show })} />
              <span>{tr(r.truncated ? "qa.rowsTimeFirst" : "qa.rowsTime", { count: r.rows.length, time: seconds(r.elapsedMs) })}</span>
              {r.truncated && !r.bytesCapped && <span className="text-warning">{tr("qa.truncated", { count: r.maxRows })}</span>}
              {c.aiMs !== null && <span className="ml-auto">{tr("qa.aiTime", { time: seconds(c.aiMs) })}</span>}
            </div>
            <div className="h-[280px] overflow-hidden rounded-md border border-border">
              {c.view.show ? (
                <LazyChart result={shown} state={c.view} onChange={onView} exportName={c.question.slice(0, 40)} />
              ) : (
                <ResultGrid result={gridResult} dialect={kind ?? undefined} />
              )}
            </div>
            {(r.bytesCapped || r.cellsCut > 0) && (
              <div className="space-y-0.5 text-[11.5px] text-warning">
                {r.bytesCapped && <div>{tr("qa.bytesCapped", { count: r.rows.length })}</div>}
                {r.cellsCut > 0 && <div>{tr("qa.cellsCut", { count: r.cellsCut })}</div>}
              </div>
            )}
            {objectsAsText && (
              <div className="flex items-center gap-1 text-[11.5px] text-muted-foreground">
                <Info className="size-3 shrink-0" />
                {tr("qa.objectsAsText")}
              </div>
            )}
            {hiddenNames.length > 0 && (
              <div className="space-y-0.5 text-[11.5px] text-muted-foreground">
                <div className="flex items-center gap-1">
                  <Info className="size-3 shrink-0" />
                  {tr("qa.hiddenColumns", { columns: hiddenNames.join(", ") })}
                </div>
                {hiddenWhy.map((why) => (
                  <div key={why} className="select-text break-words pl-4">
                    {why}
                  </div>
                ))}
              </div>
            )}
          </div>
        )}

        {canSummarize && (
          <div className="space-y-1">
            {summary ? (
              <SummaryBox summary={summary} />
            ) : (
              <Button size="sm" variant="ghost" disabled={!!summarizing} onClick={() => void summarize()}>
                {summarizing ? <Loader2 className="animate-spin" /> : <Eye />}
                {tr("qa.letAiRead")}
              </Button>
            )}
            {summaryError && <div className="text-destructive">{summaryError}</div>}
          </div>
        )}

        {c.assumptions.length > 0 && <Understanding assumptions={c.assumptions} disabled={c.phase === "asking" || c.phase === "running"} onReask={lost ? undefined : onReask} />}

        {c.sqlNotKept && !c.sql.trim() && <div className="text-[12px] text-muted-foreground">{tr("common.notKept")}</div>}
        {c.sql.trim() && (
          <Fold label={tr("qa.howQueried")}>
            <HowQueried card={c} kind={kind} onOpenInQuery={onOpenInQuery} onEditSql={onEditSql} onRun={onRun} />
          </Fold>
        )}

        {c.asked && (
          <Fold
            label={tr("qa.sentToAiAsk")}
            onOpen={() => {
              if (sent === null && c.asked) aiApi.logContent(c.asked.logId).then((v) => setSent(shownKept(v.sent) ?? tr("qa.sentNotKept")), () => setSent(tr("qa.sentNotKept")));
            }}
          >
            <pre className="max-h-60 overflow-auto font-mono text-[11.5px] whitespace-pre-wrap">{sent ?? tr("qa.loading")}</pre>
          </Fold>
        )}

        {isLast && c.phase === "done" && (
          <div className="flex justify-end">
            <Button size="sm" variant="ghost" onClick={onFollowUp}>
              <CornerDownRight />
              {tr("qa.followUp")}
            </Button>
          </div>
        )}
      </div>
    </div>
  );
}

/** What the app itself sees a write change (not the AI's word), and about how many rows. */
/** What the AI wrote after reading the result: shown as text, never as HTML or Markdown. */
export function SummaryBox({ summary }: { summary: QaSummary }) {
  return (
    <div className="rounded-md bg-muted/50 px-2.5 py-1.5">
      <div className="mb-0.5 text-[11px] text-muted-foreground">{tr("qa.aiSummary", { count: summary.sentRows })}</div>
      <div>{summary.summary}</div>
      <Fold label={tr("qa.sentToAi")}>
        <pre className="max-h-60 overflow-auto font-mono text-[11.5px] whitespace-pre-wrap">{summary.sent}</pre>
      </Fold>
    </div>
  );
}

function WriteLocal({ card: c }: { card: Card }) {
  const w = c.write;
  return (
    <div className="space-y-0.5">
      <div className="text-[12px] font-medium">{tr("qa.writeLocal")}</div>
      {w && w.op && w.targets.length > 0 && <div>{tr("qa.writeTargets", { op: writeOpText(w.op), targets: w.targets.join(", ") })}</div>}
      {w && w.op && w.targets.length === 0 && <div>{writeOpText(w.op)}</div>}
      {(!w || w.unknown) && !c.writeLoading && <div>{tr("qa.writeUnknown")}</div>}
      <div className="text-[12px]">
        {c.writeLoading
          ? tr("qa.writeEstimating")
          : w && w.rows !== null
            ? w.counted
              ? tr("qa.writeRowsCounted", { rows: formatNum(Math.round(w.rows)) })
              : tr(w.rowsUpper ? "qa.writeRowsAtMost" : "qa.writeRows", { rows: formatNum(Math.round(w.rows)) })
            : tr(c.fromHistory ? "qa.writeNotReestimated" : "qa.writeNoEstimate")}
      </div>
      {w?.counted && w.sameTable && (
        <div className="text-[12px] text-warning" data-testid="qa-same-table">
          {tr("qa.writeSameTable")}
        </div>
      )}
      {w?.counted && w.notCounted && w.notCounted.length > 0 && (
        <div className="text-[12px] text-warning" data-testid="qa-not-counted">
          {tr("qa.writeAlsoChanges", { tables: w.notCounted.join(", ") })}
        </div>
      )}
      <RelatedTerms ids={["backup", "transaction"]} className="pt-1" />
    </div>
  );
}

function Waiting({ text, onCancel }: { text: string; onCancel: () => void }) {
  return (
    <div className="flex items-center gap-2 text-muted-foreground">
      <Loader2 className="size-3.5 animate-spin" />
      {text}
      <Button size="sm" variant="ghost" onClick={onCancel}>
        <Square />
        {tr("qa.stop")}
      </Button>
    </div>
  );
}

/** Ask isn't for this database (MariaDB for now, Redis): stopped before anything went to the AI
 *  or the database, and the backend's sentence says so. 「查询出错了」 in front of it would say a
 *  query ran (1.18.0 walkthrough). */
const NOT_FOR_THIS_DATABASE = new Set(["QA_MARIADB", "QA_REDIS"]);

/** A database error: the plain explanation (1.15.0) with the original kept. */
function DbProblem({ card: c, kind }: { card: Card; kind: DbKind | null }) {
  const mode = usePlainMode();
  const id = c.error ? classify({ kind: "query", message: c.error, code: c.errorCode ?? undefined, data: c.errorData ?? undefined }, kind) : null;
  const refused = !!c.errorCode && NOT_FOR_THIS_DATABASE.has(c.errorCode);
  const problem = <Problem text={refused ? (c.error ?? "") : tr("qa.errorHelp", { error: c.error ?? "" })} />;
  if (!id || mode === "off") return problem;
  const plain = { id, connId: null, kind };
  if (mode === "line")
    return (
      <div className="space-y-1.5">
        {problem}
        <PlainLine plain={plain} />
      </div>
    );
  return (
    <div className="space-y-1.5">
      <PlainBox plain={plain} />
      <Fold label={tr("plain.details")}>{problem}</Fold>
    </div>
  );
}

function Problem({ text }: { text: string }) {
  return <div className="rounded-md bg-destructive/10 px-2.5 py-1.5 text-destructive">{text}</div>;
}

/** An `AI_…` code: the AI gave nothing usable; no query ran. */
export function isAiError(code: string | null | undefined): boolean {
  return !!code && code.startsWith("AI_");
}

/**
 * Why the AI gave nothing usable, in plain words by the error's code; `null` when the
 * backend's own message already says it (a missing key, the AI declined…).
 */
export function aiReason(code: string | null | undefined): string | null {
  if (!code) return null;
  const http = /^AI_HTTP_(\d+)$/.exec(code);
  if (http) return http[1] === "401" || http[1] === "403" ? tr("qa.aiErrAuth", { status: http[1] }) : tr("qa.aiErrHttp", { status: http[1] });
  switch (code) {
    case "AI_UNREACHABLE":
      return tr("qa.aiErrUnreachable");
    case "AI_NETWORK":
      return tr("qa.aiErrNetwork");
    case "AI_NO_RESPONSE":
    case "AI_TIMEOUT":
      return tr("qa.aiErrNoResponse");
    case "AI_NOT_JSON":
      return tr("qa.aiErrNotJson");
    case "AI_BAD_ANSWER":
    case "AI_MAX_TOKENS":
      return tr("qa.aiErrBadAnswer");
    case "AI_FAILED":
      return tr("qa.aiErrOther");
    default:
      return null;
  }
}

/** `onRetry` absent: the question can't be asked again (it wasn't kept), no Retry. */
function AiProblem({ card: c, onRetry }: { card: Card; onRetry?: () => void }) {
  const reason = aiReason(c.errorCode);
  return (
    <div className="space-y-1.5 rounded-md bg-destructive/10 px-2.5 py-2">
      <div className="text-destructive">{tr("qa.aiErrorHelp", { reason: reason ?? c.error ?? "" })}</div>
      <div className="flex flex-wrap gap-1.5">
        {onRetry && (
          <Button size="sm" variant="secondary" onClick={onRetry}>
            <RotateCcw />
            {tr("qa.retry")}
          </Button>
        )}
        <Button size="sm" variant="ghost" onClick={() => useUi.getState().openSettings("ai")}>
          <Settings2 />
          {tr("qa.aiSettings")}
        </Button>
      </div>
      {reason && c.error && (
        <Fold label={tr("qa.errorDetails")}>
          <pre className="font-mono text-[11.5px] whitespace-pre-wrap text-muted-foreground">{c.error}</pre>
        </Fold>
      )}
    </div>
  );
}

function Fold({ label, children, onOpen }: { label: string; children: React.ReactNode; onOpen?: () => void }) {
  const [open, setOpen] = useState(false);
  return (
    <div>
      <button
        className="flex items-center gap-1 text-[12px] text-muted-foreground hover:text-foreground"
        onClick={() => {
          if (!open) onOpen?.();
          setOpen(!open);
        }}
        aria-expanded={open}
      >
        {open ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />}
        {label}
      </button>
      {open && <div className="mt-1 pl-4">{children}</div>}
    </div>
  );
}

/**
 * Ends the edit of item `i`: Escape (`cancel`) puts back what it was before this edit; Enter or
 * leaving the field (`save`) keeps it, and an item left empty is removed, never sent as an
 * empty item.
 */
export function finishEdit(items: Assumption[], i: number, before: Assumption | undefined, how: "save" | "cancel"): Assumption[] {
  if (how === "cancel") return before ? items.map((x, j) => (j === i ? before : x)) : items;
  return items[i] && !items[i].text.trim() ? items.filter((_, j) => j !== i) : items;
}

/**
 * 「我是这样理解的」: each item can be changed; then 「按改过的理解重新问」. Without `onReask` (the
 * question wasn't kept, so it can't be asked again) the items are only shown.
 */
export function Understanding({ assumptions, disabled, onReask }: { assumptions: Assumption[]; disabled: boolean; onReask?: (a: Assumption[]) => void }) {
  const locked = disabled || !onReask;
  const [items, setItems] = useState(assumptions);
  const [editing, setEditing] = useState<number | null>(null);
  const before = useRef<Assumption | undefined>(undefined);
  useEffect(() => setItems(assumptions), [assumptions]);
  const changed = items.length !== assumptions.length || items.some((a, i) => a.text !== assumptions[i]?.text);
  const start = (i: number) => {
    before.current = items[i];
    setEditing(i);
  };
  const finish = (i: number, how: "save" | "cancel") => {
    setItems((xs) => finishEdit(xs, i, before.current, how));
    setEditing(null);
  };
  return (
    <div className="space-y-1">
      <div className="text-[12px] font-medium text-muted-foreground">{tr("qa.understood")}</div>
      <ul className="space-y-0.5">
        {items.map((a, i) => (
          <li key={i} className="group flex items-start gap-1.5">
            <span className="mt-[7px] size-1 shrink-0 rounded-full bg-muted-foreground" />
            {editing === i ? (
              <input
                autoFocus
                className="flex-1 rounded border border-input-border bg-input px-1.5 py-0.5"
                maxLength={300}
                value={a.text}
                onChange={(e) => setItems(items.map((x, j) => (j === i ? { text: e.target.value, edited: true } : x)))}
                onBlur={() => finish(i, "save")}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && !e.nativeEvent.isComposing) {
                    e.preventDefault();
                    finish(i, "save");
                  } else if (e.key === "Escape") {
                    // Undo this edit only; the dialog / tab doesn't see the key.
                    e.preventDefault();
                    e.stopPropagation();
                    finish(i, "cancel");
                  }
                }}
              />
            ) : (
              <span
                className={cn("flex-1", a.edited && "text-primary", !locked && "cursor-text")}
                onClick={() => {
                  if (!locked) start(i);
                }}
              >
                {a.text}
              </span>
            )}
            {editing !== i && !locked && (
              <button className="opacity-40 group-hover:opacity-70 hover:opacity-100 focus-visible:opacity-100" onClick={() => start(i)} title={tr("qa.editItem")} aria-label={tr("qa.editItem")}>
                <Pencil className="size-3" />
              </button>
            )}
          </li>
        ))}
      </ul>
      {changed && onReask && (
        <div className="flex gap-2">
          <Button size="sm" disabled={disabled} onClick={() => onReask(items)}>
            <RotateCcw />
            {tr("qa.reask")}
          </Button>
          <Button size="sm" variant="ghost" onClick={() => setItems(assumptions)}>
            {tr("qa.undoEdits")}
          </Button>
        </div>
      )}
    </div>
  );
}

function HowQueried({ card: c, kind, onOpenInQuery, onEditSql, onRun }: { card: Card; kind: DbKind | null; onOpenInQuery: () => void; onEditSql: (sql: string) => void; onRun: () => void }) {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(c.sql);
  const [copied, setCopied] = useState(false);
  return (
    <div className="space-y-1.5">
      {c.asked?.answer.explanation && c.asked.answer.understood && <p className="text-muted-foreground">{c.asked.answer.explanation}</p>}
      {editing ? (
        <textarea
          className="h-32 w-full rounded-md border border-input-border bg-input p-2 font-mono text-[12px]"
          value={draft}
          spellCheck={false}
          onChange={(e) => setDraft(e.target.value)}
        />
      ) : (
        <pre className="overflow-auto rounded-md border border-border bg-muted/40 p-2 font-mono text-[12px] whitespace-pre-wrap">{lineEnds(c.sql)}</pre>
      )}
      <div className="flex flex-wrap gap-1.5">
        {editing ? (
          <>
            <Button
              size="sm"
              disabled={!draft.trim() || c.phase === "running"}
              onClick={() => {
                onEditSql(draft);
                setEditing(false);
                // The card's SQL updates first; run on the next tick.
                window.setTimeout(onRun, 0);
              }}
            >
              <Play />
              {tr("qa.runEdited")}
            </Button>
            <Button size="sm" variant="ghost" onClick={() => { setDraft(c.sql); setEditing(false); }}>
              {tr("common.cancel")}
            </Button>
          </>
        ) : (
          <>
            <Button
              size="sm"
              variant="ghost"
              onClick={() => {
                void writeText(c.sql);
                setCopied(true);
                window.setTimeout(() => setCopied(false), 1500);
              }}
            >
              <Copy />
              {copied ? tr("qa.copied") : tr("qa.copy")}
            </Button>
            <Button size="sm" variant="ghost" onClick={onOpenInQuery}>
              <SquareTerminal />
              {tr("qa.openInQuery")}
            </Button>
            {c.outcome !== "write" && kind !== "redis" && (
              <Button size="sm" variant="ghost" disabled={c.phase === "running" || c.phase === "asking"} onClick={() => { setDraft(c.sql); setEditing(true); }}>
                <Pencil />
                {tr("qa.editAndRun")}
              </Button>
            )}
          </>
        )}
      </div>
    </div>
  );
}

const OUTCOME_TEXT: Record<Outcome, () => string> = {
  ok: () => tr("qa.outcomeOk"),
  empty: () => tr("qa.outcomeEmpty"),
  error: () => tr("qa.outcomeError"),
  timeout: () => tr("qa.outcomeTimeout"),
  slow: () => tr("qa.outcomeSlow"),
  write: () => tr("qa.outcomeWrite"),
  notUnderstood: () => tr("qa.outcomeNotUnderstood"),
  cancelled: () => tr("qa.outcomeCancelled"),
  pending: () => tr("qa.outcomePending"),
};

export function HistoryPanel({ entries, onOpen, onDelete, onClear, onClose }: { entries: HistoryEntry[]; onOpen: (e: HistoryEntry) => void; onDelete: (id: string) => void; onClear: () => void; onClose: () => void }) {
  const ids = new Set(entries.map((e) => e.id));
  return (
    <div className="flex w-72 shrink-0 flex-col border-l border-border">
      <div className="flex items-center gap-1 border-b border-border px-2.5 py-1.5 text-[12px] font-medium">
        {tr("qa.history")}
        <div className="ml-auto flex items-center gap-1">
          <Button size="sm" variant="ghost" disabled={entries.length === 0} onClick={onClear}>
            {tr("qa.clearHistory")}
          </Button>
          <button className="opacity-70 hover:opacity-100" onClick={onClose} aria-label={tr("common.close")}>
            <X className="size-3.5" />
          </button>
        </div>
      </div>
      <div className="min-h-0 flex-1 overflow-auto">
        {entries.length === 0 && <div className="px-3 py-4 text-[12px] text-muted-foreground">{tr("qa.historyEmpty")}</div>}
        {entries.map((e) => (
          <div key={e.id} className="group flex items-start gap-1 border-b border-border/60 px-2.5 py-1.5 hover:bg-hover">
            <button className="min-w-0 flex-1 text-left" onClick={() => onOpen(e)}>
              <div className="flex items-start gap-1 text-[12.5px]">
                {e.parent && ids.has(e.parent) && <CornerDownRight className="mt-0.5 size-3 shrink-0 text-muted-foreground" />}
                <span className="line-clamp-2">{shownKept(e.question)}</span>
              </div>
              <div className="text-[11px] text-muted-foreground">
                {new Date(e.at).toLocaleString(locale())} · {(OUTCOME_TEXT[e.outcome] ?? OUTCOME_TEXT.pending)()}
                {e.database ? ` · ${e.database}` : ""}
              </div>
            </button>
            <button className="mt-0.5 opacity-0 group-hover:opacity-70 hover:opacity-100" onClick={() => onDelete(e.id)} title={tr("qa.deleteEntry")} aria-label={tr("qa.deleteEntry")}>
              <Trash2 className="size-3.5" />
            </button>
          </div>
        ))}
      </div>
    </div>
  );
}

export function SettingsDialog({ connId, info, onClose }: { connId: string; info: ConnQaInfo; onClose: () => void }) {
  const [conn, setConn] = useState(info.conn);
  // Read again after the environment changed: production's switch is its own.
  useEffect(() => setConn(info.conn), [info.conn, info.production]);
  const [limits, setLimits] = useState<QaSettings | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    qaApi.settings().then(setLimits, (e) => setError(toDbError(e).message));
  }, []);
  // Kept per environment: what was chosen for a test database never carries over to production.
  const autoRun = info.production ? conn.autoRunProd === true : (conn.autoRun ?? true);
  const setAutoRun = async (on: boolean) => {
    if (!info.production) return setConn({ ...conn, autoRun: on });
    if (on) {
      const ok = await confirmAction({ title: tr("qa.autoRunProdTitle"), message: tr("qa.autoRunProdRisk"), confirmLabel: tr("qa.autoRunProdOn"), tone: "prod" });
      if (!ok) return;
    }
    setConn({ ...conn, autoRunProd: on || undefined });
  };
  const saveAll = async () => {
    try {
      await qaApi.setConn(connId, conn);
      if (limits) await qaApi.setSettings(limits);
      onClose();
    } catch (e) {
      setError(toDbError(e).message);
    }
  };
  const num = (k: keyof QaSettings, min: number, max: number) => (
    <input
      type="number"
      className="w-24 rounded border border-input-border bg-input px-1.5 py-0.5 text-right"
      min={min}
      max={max}
      value={limits ? limits[k] : ""}
      onChange={(e) => limits && setLimits({ ...limits, [k]: Math.min(max, Math.max(min, Number(e.target.value) || min)) })}
    />
  );
  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="max-w-lg">
        <DialogHeader>
          <div className="text-[14px] font-semibold">{tr("qa.settingsTitle")}</div>
        </DialogHeader>
        <div className="space-y-3 px-5 pb-4 text-[12.5px]">
          <label className="flex items-start gap-2">
            <input type="checkbox" className="mt-0.5" checked={autoRun} onChange={(e) => void setAutoRun(e.target.checked)} />
            <span>
              {tr("qa.autoRun")}
              <span className="block text-[11.5px] text-muted-foreground">{info.production ? tr("qa.autoRunProd") : tr("qa.autoRunHelp")}</span>
              {info.production ? (
                <span className="block text-[11.5px] text-warning">{tr("qa.autoRunProdRisk")}</span>
              ) : (
                <span className="block text-[11.5px] text-muted-foreground">{tr("qa.autoRunTestOnly")}</span>
              )}
            </span>
          </label>
          <label className={cn("flex items-start gap-2", info.production && "opacity-50")}>
            <input type="checkbox" className="mt-0.5" disabled={info.production} checked={conn.aiSeesResults && !info.production} onChange={(e) => setConn({ ...conn, aiSeesResults: e.target.checked })} />
            <span>
              {tr("qa.aiSeesResults")}
              <span className="block text-[11.5px] text-muted-foreground">{info.production ? tr("qa.aiSeesResultsProd") : tr("qa.aiSeesResultsHelp")}</span>
            </span>
          </label>
          <label className={cn("flex items-start gap-2", info.production && "opacity-50")}>
            <input type="checkbox" className="mt-0.5" disabled={info.production} checked={conn.overviewSamples && !info.production} onChange={(e) => setConn({ ...conn, overviewSamples: e.target.checked })} />
            <span>
              {tr("qa.overviewSamples")}
              <span className="block text-[11.5px] text-muted-foreground">{tr("qa.overviewSamplesHelp")}</span>
            </span>
          </label>
          <div className="space-y-1.5 border-t border-border pt-3">
            <div className="font-medium">{tr("qa.limits")}</div>
            <div className="text-[11.5px] text-muted-foreground">{tr("qa.limitsHelp")}</div>
            <div className="grid grid-cols-[1fr_auto] items-center gap-x-3 gap-y-1.5">
              <span>{tr("qa.limitTimeout")}</span>
              {num("timeoutSecs", 1, 120)}
              <span>{tr("qa.limitRows")}</span>
              {num("maxRows", 10, 10000)}
              <span>{tr("qa.limitCost")}</span>
              {num("maxCost", 1000, 1e12)}
              <span>{tr("qa.limitEstRows")}</span>
              {num("maxEstRows", 1000, 1e12)}
            </div>
          </div>
          {error && <div className="text-destructive">{error}</div>}
        </div>
        <DialogFooter>
          <Button variant="ghost" onClick={onClose}>
            {tr("common.cancel")}
          </Button>
          <Button onClick={() => void saveAll()}>{tr("common.save")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

/** The overview as text the owner can change (kept in the notes folder). */
export function overviewText(a: QaOverview["answer"]): string {
  const lines: string[] = [a.purpose.trim()];
  if (a.entities.length) {
    lines.push("", tr("qa.ovEntities"));
    for (const e of a.entities) lines.push(`- ${e.name}${e.tables.length ? ` (${e.tables.join(", ")})` : ""}: ${e.description}`);
  }
  if (a.relations.length) {
    lines.push("", tr("qa.ovRelations"));
    for (const r of a.relations) lines.push(`- ${r}`);
  }
  if (a.important.length) {
    lines.push("", tr("qa.ovImportant"));
    for (const i of a.important) lines.push(`- ${i.table}: ${i.why}`);
  }
  return lines.join("\n").trim();
}

function splitTable(name: string): { schema: string | null; table: string } {
  const dot = name.indexOf(".");
  return dot > 0 ? { schema: name.slice(0, dot), table: name.slice(dot + 1) } : { schema: null, table: name };
}

/**
 * What the exported Markdown is titled (and its file named) after: the connection's name, with
 * the database when there are several (SQLite's is always "main").
 */
export function exportTitle(kind: DbKind | null, connName: string | undefined, database: string): string {
  if (!connName) return database;
  if (kind === "sqlite" || !database || database === connName) return connName;
  return `${connName} · ${database}`;
}

/** A line under the overview: `warn` for what wasn't saved or wasn't changed (amber, like a cut result). */
export interface Notice {
  text: string;
  warn: boolean;
}

/** What saving the overview did, line by line; only what was done is green. */
export function saveNotices(r: OverviewSaved): Notice[] {
  const out: Notice[] = [{ text: r.filled > 0 ? tr("qa.ovSavedFilled", { count: r.filled }) : tr("qa.ovSaved"), warn: false }];
  if (r.toNotes) out.push({ text: tr("qa.ovSavedNotes"), warn: false });
  if (r.termOver)
    out.push({
      text: tr(r.termOver.appending ? "qa.ovTermTooLongAppend" : "qa.ovTermTooLong", { length: r.termOver.length, limit: r.termOver.limit, over: r.termOver.over }),
      warn: true,
    });
  if (r.alreadyInNotes) out.push({ text: tr("qa.ovAlreadyInNotes"), warn: true });
  if (r.kept.length) out.push({ text: tr("qa.ovKept", { tables: r.kept.join(", ") }), warn: true });
  if (r.unknown.length) out.push({ text: tr("qa.ovUnknown", { tables: r.unknown.join(", ") }), warn: true });
  return out;
}

interface OverviewItem extends TableLine {
  key: string;
  checked: boolean;
}

export function OverviewDialog({ connId, connName, database, kind, info, onClose }: { connId: string; connName?: string; database: string | null; kind: DbKind | null; info: ConnQaInfo; onClose: () => void }) {
  const [result, setResult] = useState<QaOverview | null>(null);
  const [text, setText] = useState("");
  const [edited, setEdited] = useState(false);
  // One line per table: listed one by one, none ticked at first, each can be changed or removed.
  const [items, setItems] = useState<OverviewItem[]>([]);
  const [toNotes, setToNotes] = useState(false);
  const [noteMode, setNoteMode] = useState<NoteMode>("append");
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<Notice[]>([]);
  const [requestId, setRequestId] = useState<string | null>(null);
  // 让 AI 写 (让 AI 重写) comes back where Stop was: a second click meant for Stop doesn't ask the AI again.
  const generateHold = useHoldAfterRun(!!requestId);
  const inflight = useInflight();
  const dbKey = kind === "sqlite" ? "main" : (database ?? "");

  useEffect(() => {
    qaApi.overviewGet(connId, dbKey).then((s) => {
      if (s) setText(s.text);
    }, () => {});
  }, [connId, dbKey]);

  const generate = async () => {
    const id = uid();
    setRequestId(id);
    setError(null);
    setNotice([]);
    try {
      const r = await inflight.track(id, () => qaApi.overview(id, connId, database));
      setResult(r);
      setText(overviewText(r.answer));
      setItems(r.answer.tableNotes.map((t, i) => ({ key: `${i}`, ...splitTable(t.table), text: t.text, replace: false, checked: false })));
      setEdited(false);
    } catch (e) {
      setError(toDbError(e).message);
    }
    setRequestId(null);
  };

  const picked = (): TableLine[] => items.filter((i) => i.checked && i.text.trim()).map(({ schema, table, text, replace }) => ({ schema, table, text, replace }));
  const patchItem = (key: string, patch: Partial<OverviewItem>) => setItems(items.map((i) => (i.key === key ? { ...i, ...patch } : i)));

  const saveIt = async () => {
    setError(null);
    try {
      const r = await qaApi.overviewSave({ connId, database: dbKey, text, edited, fill: picked(), toNotes: toNotes ? noteMode : null });
      setNotice(saveNotices(r));
    } catch (e) {
      setError(toDbError(e).message);
    }
  };

  const exportIt = async () => {
    setError(null);
    try {
      const title = exportTitle(kind, connName, dbKey);
      const name = await qaApi.overviewMdName(title);
      const path = await saveDialog({ title: tr("qa.ovExport"), defaultPath: name, filters: [{ name: "Markdown", extensions: ["md"] }] });
      if (!path) return;
      await qaApi.overviewExportMd(title, text, picked(), path);
      // Added after what saving said: a "wasn't saved" line stays in sight.
      setNotice((n) => [...n.filter((x) => x.text !== tr("qa.ovExported")), { text: tr("qa.ovExported"), warn: false }]);
    } catch (e) {
      setError(toDbError(e).message);
    }
  };

  return (
    <Dialog open onOpenChange={(o) => !o && (requestId ? void qaApi.cancel(requestId) : undefined, onClose())}>
      <DialogContent className="max-w-2xl">
        <DialogHeader>
          <div className="text-[14px] font-semibold">{tr("qa.ovTitle")}</div>
          <div className="text-[12px] text-muted-foreground">{info.production ? tr("qa.ovIntroProd") : info.conn.overviewSamples ? tr("qa.ovIntroSamples") : tr("qa.ovIntro")}</div>
        </DialogHeader>
        <div className="max-h-[70vh] space-y-2 overflow-auto px-5 pb-4 text-[12.5px]">
          {result && result.tables < result.totalTables && <div className="text-muted-foreground">{tr("qa.ovPartial", { tables: result.tables, total: result.totalTables })}</div>}
          <textarea
            className="h-56 w-full rounded-md border border-input-border bg-input p-2 text-[12.5px]"
            value={text}
            placeholder={tr("qa.ovEmpty")}
            onChange={(e) => {
              setText(e.target.value);
              setEdited(true);
            }}
          />
          {items.length > 0 && (
            <div className="space-y-1">
              <div className="font-medium">{tr("qa.ovItems")}</div>
              <div className="text-[11.5px] text-muted-foreground">{tr("qa.ovItemReplaceHelp")}</div>
              <ul className="space-y-1">
                {items.map((i) => (
                  <li key={i.key} className="flex items-center gap-2">
                    <input type="checkbox" checked={i.checked} onChange={(e) => patchItem(i.key, { checked: e.target.checked })} aria-label={i.schema ? `${i.schema}.${i.table}` : i.table} />
                    <span className="w-36 shrink-0 truncate font-mono text-[12px]" title={i.schema ? `${i.schema}.${i.table}` : i.table}>
                      {i.schema ? `${i.schema}.${i.table}` : i.table}
                    </span>
                    <input className="min-w-0 flex-1 rounded border border-input-border bg-input px-1.5 py-0.5" maxLength={500} value={i.text} onChange={(e) => patchItem(i.key, { text: e.target.value })} />
                    <label className="flex shrink-0 items-center gap-1 text-[11.5px] text-muted-foreground">
                      <input type="checkbox" checked={i.replace} disabled={!i.checked} onChange={(e) => patchItem(i.key, { replace: e.target.checked })} />
                      {tr("qa.ovItemReplace")}
                    </label>
                    <button className="opacity-60 hover:opacity-100" onClick={() => setItems(items.filter((x) => x.key !== i.key))} title={tr("qa.ovRemoveItem")} aria-label={tr("qa.ovRemoveItem")}>
                      <X className="size-3.5" />
                    </button>
                  </li>
                ))}
              </ul>
            </div>
          )}
          <div className="flex flex-wrap items-center gap-2">
            <label className="flex items-center gap-2">
              <input type="checkbox" checked={toNotes} onChange={(e) => setToNotes(e.target.checked)} />
              {tr("qa.ovToNotes")}
            </label>
            {toNotes && (
              <span className="flex items-center gap-2 text-[12px]">
                <label className="flex items-center gap-1">
                  <input type="radio" name="ov-note-mode" checked={noteMode === "append"} onChange={() => setNoteMode("append")} />
                  {tr("qa.ovAppend")}
                </label>
                <label className="flex items-center gap-1">
                  <input type="radio" name="ov-note-mode" checked={noteMode === "replace"} onChange={() => setNoteMode("replace")} />
                  {tr("qa.ovReplaceAll")}
                </label>
              </span>
            )}
          </div>
          {error && <div className="text-destructive">{error}</div>}
          {notice.map((n) => (
            <div key={n.text} className={n.warn ? "text-warning" : "text-success"}>
              {n.text}
            </div>
          ))}
        </div>
        <DialogFooter>
          {requestId ? (
            <Button key="stop" variant="secondary" onClick={() => void qaApi.cancel(requestId)}>
              <Square />
              {tr("qa.stop")}
            </Button>
          ) : (
            <Button key="generate" variant="secondary" hold={generateHold} onClick={() => void generate()}>
              <Sparkles />
              {text ? tr("qa.ovAgain") : tr("qa.ovGenerate")}
            </Button>
          )}
          <Button variant="ghost" disabled={!text.trim() || !!requestId} onClick={() => void exportIt()}>
            {tr("qa.ovExport")}
          </Button>
          <Button disabled={!text.trim() || !!requestId} onClick={() => void saveIt()}>
            {tr("common.save")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
