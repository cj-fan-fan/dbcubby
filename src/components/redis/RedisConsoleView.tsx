import { ChevronDown, CircleStop, CornerDownLeft, Eraser, Loader2, Square } from "lucide-react";
import { redisHistory, rememberRedisLine } from "@/lib/keptLocally";
import { consoleInputOf, noteConsoleInput } from "@/lib/openTabs";
import { Fragment, useCallback, useEffect, useRef, useState } from "react";

import { Button } from "@/components/ui/button";
import { ProdBadge, TbHide, TbText, Toolbar } from "@/components/ui/toolbar";
import { useHoldAfterRun } from "@/hooks/useClickHold";
import { api, toDbError } from "@/lib/api";
import { registerTabActions } from "@/lib/commands";
import { notifyHistory } from "@/lib/historyBus";
import { isHex } from "@/lib/redis";
import type { DbError, KvBytes, Resp } from "@/lib/types";
import { PlainLine, usePlainMode } from "@/components/novice/PlainError";
import { classify, redisReplyError } from "@/lib/plain/classify";
import { cn, formatCount, formatMs } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import type { Place } from "@/lib/place";
import { type RedisConsoleTab, restoredInputs, runTyped, useTabs } from "@/stores/tabs";
import { tr, trx } from "@/i18n";

interface Entry {
  id: number;
  db: number;
  line: string;
  reply?: Resp;
  error?: DbError;
  elapsedMs?: number;
  /** Cluster: the node that answered. */
  node?: string | null;
  running?: boolean;
  cancelled?: boolean;
  /** Where the reply came from. */
  place?: Place;
}

const MAX_ENTRIES = 300;
const history = (connId: string) => redisHistory(connId);
const remember = (connId: string, line: string) => rememberRedisLine(connId, line);

let entryId = 0;

export function RedisConsoleView({ tab, active }: { tab: RedisConsoleTab; active: boolean }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const dbs = useConnections((s) => s.redisDbs[tab.connId]);
  const dbNames = useConnections((s) => s.databases[tab.connId]);
  const prod = cfg?.environment === "prod";
  const [entries, setEntries] = useState<Entry[]>([]);
  // 1.17.0: a restored console starts with the line it had (not run yet). 1.18.0: what was typed
  // (or cleared) since then comes first: switching the language mounts this view again, and a
  // line cleared before that came back.
  const [line, setLine] = useState(() => consoleInputOf(tab.id) ?? restoredInputs.get(tab.id) ?? "");
  useEffect(() => {
    noteConsoleInput(tab.id, line);
    useTabs.getState().updateText(tab.id, line);
  }, [tab.id, line]);
  const [cursor, setCursor] = useState<number | null>(null);
  const draft = useRef("");
  const input = useRef<HTMLInputElement>(null);
  const log = useRef<HTMLDivElement>(null);
  // Run comes back where Stop was: a second click meant for Stop doesn't send the line again; the
  // focus goes back to the line if it went with Stop.
  const runHold = useHoldAfterRun(!!tab.busy, { of: tab.id, refocus: active ? () => input.current?.focus() : undefined });
  const { session, patchTab } = useTabs.getState();

  useEffect(() => {
    if (active) requestAnimationFrame(() => input.current?.focus());
  }, [active]);

  useEffect(() => {
    log.current?.scrollTo({ top: log.current.scrollHeight });
  }, [entries]);

  // For the line above the tab: which places the replies shown came from.
  useEffect(() => {
    const shown = [...new Map(entries.flatMap((e) => (e.place ? [[e.place.key, e.place] as const] : []))).values()];
    patchTab(tab.id, { shown });
  }, [entries, patchTab, tab.id]);

  const patchEntry = (id: number, p: Partial<Entry>) =>
    setEntries((list) => list.map((e) => (e.id === id ? { ...e, ...p } : e)));

  const run = useCallback(async () => {
    const text = line.trim();
    if (!text || tab.busy) return;
    if (/^(clear|cls)$/i.test(text)) {
      setEntries([]);
      setLine("");
      return;
    }
    void remember(tab.connId, text);
    setCursor(null);
    setLine("");
    const id = ++entryId;
    const db = tab.db;
    setEntries((list) => [...list.slice(-(MAX_ENTRIES - 1)), { id, db, line: text, running: true }]);

    try {
      const check = await session(tab.id, (sid) => api.redisCheck(sid, text));
      const { confirmRedis } = await import("@/components/run/runCheck");
      const confirm = (asProd: boolean) => confirmRedis(asProd, text, db, check, () => api.redisDatabases(tab.connId));
      if (!(await confirm(prod))) {
        patchEntry(id, { running: false, cancelled: true });
        return;
      }
      patchTab(tab.id, { busy: true, status: { text: tr("redis.running", { name: check.name }) } });
      const r = await runTyped(tab.id, text, { prod, confirmProd: () => confirm(true) }, (from) =>
        session(tab.id, (sid) => api.redisCommand(sid, from, db, text)).finally(notifyHistory),
      );
      patchEntry(id, { running: false, place: r.place, reply: r.reply, elapsedMs: r.elapsedMs, node: r.node });
      patchTab(tab.id, {
        busy: false,
        db: r.db,
        status: { text: `${check.name} · ${formatMs(r.elapsedMs)}`, tone: r.reply.t === "error" ? "error" : undefined },
      });
      if (check.write) void useConnections.getState().redisChanged(tab.connId, r.db);
    } catch (e) {
      const err = toDbError(e);
      const cancelled = err.code === "CANCELLED" || err.code === "BACKUP_NOT_RUN";
      patchEntry(id, { running: false, error: cancelled ? undefined : err, cancelled });
      patchTab(tab.id, {
        busy: false,
        status: cancelled ? { text: tr("layout.stopped") } : { text: err.message, tone: "error" },
      });
    } finally {
      requestAnimationFrame(() => input.current?.focus());
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [line, tab.busy, tab.connId, tab.db, tab.id, prod, session, patchTab]);

  const lineRef = useRef(line);
  lineRef.current = line;
  useEffect(
    () =>
      registerTabActions(tab.id, {
        run: () => void run(),
        // One command per line: history entries replace the input.
        insert: (text) => {
          setLine(text.replace(/\s*\n\s*/g, " ").trim());
          setCursor(null);
          requestAnimationFrame(() => input.current?.focus());
        },
        currentText: () => lineRef.current,
      }),
    [tab.id, run],
  );

  const stop = () => {
    if (tab.sessionId) void api.cancel(tab.sessionId).catch(() => {});
  };

  const onKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    const h = history(tab.connId);
    if (e.key === "Enter" && !e.nativeEvent.isComposing) {
      e.preventDefault();
      void run();
    } else if (e.key === "ArrowUp") {
      if (h.length === 0) return;
      e.preventDefault();
      if (cursor === null) draft.current = line;
      const next = cursor === null ? h.length - 1 : Math.max(0, cursor - 1);
      setCursor(next);
      setLine(h[next]);
    } else if (e.key === "ArrowDown") {
      if (cursor === null) return;
      e.preventDefault();
      const next = cursor + 1;
      if (next >= h.length) {
        setCursor(null);
        setLine(draft.current);
      } else {
        setCursor(next);
        setLine(h[next]);
      }
    } else if (e.key === "l" && e.ctrlKey) {
      e.preventDefault();
      setEntries([]);
    }
  };

  const count = (i: number) => dbs?.find((d) => d.index === i)?.keys;

  return (
    <div className="flex h-full min-h-0 flex-col">
      <Toolbar prod={prod} className="px-3">
        <span className="text-[13px] font-medium">
          Redis<TbHide step={2}> {tr("redis.console")}</TbHide>
        </span>
        <TbHide className="text-xs text-faint-foreground">{tr("redis.historyLClear")}</TbHide>
        <Button variant="ghost" size="sm" onClick={() => setEntries([])} title={tr("redis.clearOutput")}>
          <Eraser />
          <TbText>{tr("settings.clear")}</TbText>
        </Button>
        <div className="ml-auto flex min-w-0 items-center gap-2 text-xs text-muted-foreground">
          {prod && <ProdBadge />}
          <span className="truncate" title={cfg?.name} data-tb-keep="80">
            {cfg?.name}
          </span>
          <label className="relative flex items-center">
            <select
              value={tab.db}
              onChange={(e) => patchTab(tab.id, { db: Number(e.target.value) })}
              className="h-6 appearance-none rounded-md border border-border bg-transparent pr-6 pl-2 text-xs text-foreground hover:bg-hover"
              title={tr("tabs.database")}
            >
              {(dbNames ?? Array.from({ length: 16 }, (_, i) => `db${i}`)).map((name, i) => (
                <option key={name} value={i}>
                  {name}
                  {count(i) ? tr("redis.countInParens", { count: formatCount(count(i)!) }) : ""}
                </option>
              ))}
            </select>
            <ChevronDown className="pointer-events-none absolute right-1.5 size-3" />
          </label>
        </div>
      </Toolbar>

      <div
        ref={log}
        className="selectable min-h-0 flex-1 overflow-auto px-3 py-2 font-mono text-[12px] leading-[1.6]"
        onMouseUp={() => {
          if (!window.getSelection()?.toString()) input.current?.focus();
        }}
      >
        {entries.length === 0 && (
          <div className="font-sans text-xs leading-relaxed text-faint-foreground">
            {trx("redis.typeRedisCommandPressReturn", { example: <code className="font-mono">GET app:config:limits</code>, bigCmd: <code className="font-mono">HGETALL</code>, scanCmd: <code className="font-mono">HSCAN key 0 COUNT 100</code> })}<br />
            {tr("redis.dangerousCommandsSuchFLUSHALLFLUSHDB")}</div>
        )}
        {entries.map((e) => (
          <div key={e.id} className="mb-2">
            <div className="flex items-baseline gap-2">
              <span className="shrink-0 text-faint-foreground">db{e.db}&gt;</span>
              <span className="min-w-0 break-all text-foreground">{e.line}</span>
              {e.elapsedMs !== undefined && (
                <span className="ml-auto shrink-0 font-sans text-[10.5px] text-faint-foreground">
                  {e.node ? `${e.node} · ` : ""}
                  {formatMs(e.elapsedMs)}
                </span>
              )}
            </div>
            <div className="pl-[2ch]">
              {e.running ? (
                <span className="flex items-center gap-1 font-sans text-xs text-muted-foreground">
                  <Loader2 className="size-3 animate-spin" /> {tr("redis.runningMenu")}</span>
              ) : e.cancelled ? (
                <span className="flex items-center gap-1 font-sans text-xs text-muted-foreground">
                  <CircleStop className="size-3" /> {tr("redis.canceled")}</span>
              ) : e.error ? (
                <span className="break-all text-destructive">
                  (error) {e.error.message}
                  {e.error.hint ? <span className="block font-sans text-xs text-muted-foreground">{e.error.hint}</span> : null}
                </span>
              ) : e.reply ? (
                <RespView value={e.reply} />
              ) : null}
            </div>
          </div>
        ))}
      </div>

      <form
        className={cn("flex h-10 shrink-0 items-center gap-2 border-t border-border px-3", prod && "bg-prod-soft")}
        onSubmit={(e) => {
          e.preventDefault();
          void run();
        }}
      >
        <span className="font-mono text-[12px] text-muted-foreground">db{tab.db}&gt;</span>
        <input
          ref={input}
          value={line}
          onChange={(e) => {
            setLine(e.target.value);
            setCursor(null);
          }}
          onKeyDown={onKeyDown}
          spellCheck={false}
          autoCorrect="off"
          autoCapitalize="off"
          placeholder={tr("redis.typeCommandPressReturnRun")}
          className="h-7 min-w-0 flex-1 bg-transparent font-mono text-[12.5px] text-foreground placeholder:font-sans placeholder:text-faint-foreground"
        />
        {tab.busy ? (
          <Button key="stop" type="button" size="sm" variant="secondary" onClick={stop} title={tr("redis.stopClosesConsolesConnectionReconnec")}>
            <Square className="fill-current text-destructive" />
            {tr("tabs.stop")}</Button>
        ) : (
          <Button key="run" type="submit" size="sm" hold={runHold} disabled={!line.trim()}>
            <CornerDownLeft />
            {tr("common.run")}</Button>
        )}
      </form>
    </div>
  );
}

function quote(b: KvBytes): { text: string; binary: boolean } {
  if (isHex(b)) return { text: `0x${b.hex.toUpperCase()}`, binary: true };
  return { text: JSON.stringify(b), binary: false };
}

/** A reply the way redis-cli prints it, colored by RESP type. */
function RespView({ value }: { value: Resp }) {
  switch (value.t) {
    case "nil":
      return <span className="text-faint-foreground">(nil)</span>;
    case "int":
      return (
        <span>
          <span className="text-faint-foreground">(integer) </span>
          <span className="text-[var(--syn-number)]">{value.v}</span>
        </span>
      );
    case "double":
      return (
        <span>
          <span className="text-faint-foreground">(double) </span>
          <span className="text-[var(--syn-number)]">{value.v}</span>
        </span>
      );
    case "bool":
      return <span className="text-[var(--syn-keyword)]">({String(value.v)})</span>;
    case "status":
      return <span className="text-success">{value.v}</span>;
    case "error":
      return (
        <>
          <span className="break-all text-destructive">(error) {value.v}</span>
          <ReplyPlain text={value.v} />
        </>
      );
    case "str": {
      const q = quote(value.v);
      return (
        <span className={cn("break-all whitespace-pre-wrap", q.binary ? "text-[var(--syn-type)]" : "text-[var(--syn-string)]")}>
          {q.text}
        </span>
      );
    }
    case "array":
    case "set": {
      if (value.items.length === 0 && value.omitted === 0)
        return <span className="text-faint-foreground">{value.t === "set" ? "(empty set)" : "(empty array)"}</span>;
      const width = String(value.items.length).length;
      return (
        <div>
          {value.items.map((item, i) => (
            <div key={i} className="flex">
              <span className="shrink-0 text-faint-foreground" style={{ minWidth: `${width + 2}ch` }}>
                {i + 1}
                {value.t === "set" ? "~" : ")"}
              </span>
              <div className="min-w-0">
                <RespView value={item} />
              </div>
            </div>
          ))}
          {value.omitted > 0 && (
            <div className="font-sans text-xs text-muted-foreground">{tr("redis.moreNotShown", { omitted: formatCount(value.omitted) })}</div>
          )}
        </div>
      );
    }
    case "map": {
      if (value.entries.length === 0 && value.omitted === 0) return <span className="text-faint-foreground">(empty hash)</span>;
      const width = String(value.entries.length).length;
      return (
        <div>
          {value.entries.map(([k, v], i) => (
            <Fragment key={i}>
              <div className="flex">
                <span className="shrink-0 text-faint-foreground" style={{ minWidth: `${width + 2}ch` }}>
                  {i + 1}#
                </span>
                <div className="flex min-w-0 gap-1">
                  <RespView value={k} />
                  <span className="shrink-0 text-faint-foreground">=&gt;</span>
                  <div className="min-w-0">
                    <RespView value={v} />
                  </div>
                </div>
              </div>
            </Fragment>
          ))}
          {value.omitted > 0 && (
            <div className="font-sans text-xs text-muted-foreground">{tr("redis.moreNotShown", { omitted: formatCount(value.omitted) })}</div>
          )}
        </div>
      );
    }
  }
}

/** 大白话 (1.15.0) under an error reply, chosen by its first word (the console keeps the reply). */
function ReplyPlain({ text }: { text: string }) {
  const mode = usePlainMode();
  const id = classify(redisReplyError(text), "redis");
  if (!id || mode === "off") return null;
  return <PlainLine plain={{ id, connId: null, kind: "redis" }} className="mt-0.5 font-sans" />;
}
