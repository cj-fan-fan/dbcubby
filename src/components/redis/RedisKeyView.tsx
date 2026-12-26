import { Clock, Loader2, PencilLine, Plus, RefreshCw, Save, Search, Trash2, Undo2, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Group, Panel, Separator } from "react-resizable-panels";

import { ResultGrid } from "@/components/grid/ResultGrid";
import { ErrorPanel } from "@/components/tabs/ErrorPanel";
import { Button } from "@/components/ui/button";
import { confirmAction, confirmProdWrite, promptText } from "@/components/ui/confirm";
import { NAME, ProdBadge, TbText, Toolbar } from "@/components/ui/toolbar";
import { api, toDbError } from "@/lib/api";
import { bytesCell, bytesId, bytesText, hexDump, isHex, ttlText, typeInfo } from "@/lib/redis";
import type { Cell, ColumnMeta, DbError, FieldValue, KeyInfo, KvBytes, QueryResult, WriteOp } from "@/lib/types";
import { cn, formatBytes, formatCount } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { blockedWhy, type RedisKeyTab, stuck, tabSeen, useTabs } from "@/stores/tabs";

import { type EditorValue, fromEditor, sameEditor, toEditor, ValueEditor } from "./ValueEditor";
import { tr } from "@/i18n";
import { useLocalDraft } from "@/lib/localDrafts";
import { registerTabSave } from "@/lib/commands";
import { useUi } from "@/stores/ui";

/** Elements per page for hash / set / zset / list / stream. */
const PAGE = 200;

type Collection = "hash" | "list" | "set" | "zset" | "stream";

type Entry =
  | { type: "hash"; field: KvBytes; value: KvBytes }
  | { type: "list"; index: number; value: KvBytes }
  | { type: "set"; member: KvBytes }
  | { type: "zset"; member: KvBytes; score: string }
  | { type: "stream"; id: string; fields: FieldValue[] };

const UNIT: Record<string, string> = {
  get hash() { return tr("redis.fields"); },
  get list() { return tr("redis.elements"); },
  get set() { return tr("redis.members"); },
  get zset() { return tr("redis.members"); },
  get stream() { return tr("redis.messages"); },
  get string() { return tr("redis.bytes"); },
};

const useBlocked = (tab: RedisKeyTab) => blockedWhy(tab, useConnections((s) => s.places[tab.connId]));

/** Write helper: confirms on production connections, then runs the op on the tab's session. */
function useWriter(tab: RedisKeyTab) {
  const prod = useConnections((s) => s.configs.find((c) => c.id === tab.connId)?.environment === "prod");
  return useCallback(
    async (op: WriteOp, what: string): Promise<boolean> => {
      if (stuck(tab.id)) return false;
      if (!(await confirmProdWrite(prod, what, bytesText(tab.key)))) return false;
      await useTabs.getState().session(tab.id, (sid) => api.redisWrite(sid, tabSeen(tab), tab.db, op));
      return true;
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps -- of the tab, only these count
    [prod, tab.id, tab.db, tab.key, tab.from],
  );
}

export function RedisKeyView({ tab }: { tab: RedisKeyTab }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const prod = cfg?.environment === "prod";
  const [info, setInfo] = useState<KeyInfo | null>(null);
  const [error, setError] = useState<DbError | null>(null);
  const [loading, setLoading] = useState(false);
  const [version, setVersion] = useState(0);
  const write = useWriter(tab);
  const blocked = useBlocked(tab);
  const { session, patchTab, closeTab } = useTabs.getState();

  const loadInfo = useCallback(async () => {
    setLoading(true);
    try {
      const i = await session(tab.id, (sid) => api.redisKeyInfo(sid, tab.db, tab.key), { retryRead: true });
      setInfo(i);
      setError(null);
    } catch (e) {
      setError(toDbError(e));
    } finally {
      setLoading(false);
    }
  }, [session, tab.id, tab.db, tab.key]);

  useEffect(() => {
    void loadInfo();
  }, [loadInfo, version]);

  const refresh = () => {
    if (!stuck(tab.id)) setVersion((v) => v + 1);
  };

  const run = async (op: WriteOp, what: string, after?: () => void) => {
    try {
      if (await write(op, what)) {
        after?.();
        return true;
      }
    } catch (e) {
      if (toDbError(e).code === "BACKUP_NOT_RUN") return false;
      await confirmAction({ title: tr("redis.operationFailed"), message: toDbError(e).message, confirmLabel: tr("common.close") });
    }
    return false;
  };

  const rename = async () => {
    if (isHex(tab.key) || stuck(tab.id)) return;
    const next = await promptText({
      title: tr("redis.renameKey"),
      label: tr("redis.newKeyName"),
      initial: tab.key,
      mono: true,
      confirmLabel: tr("library.rename"),
      validate: (v) => (!v ? tr("redis.keyNameCantEmpty") : v === tab.key ? tr("redis.sameBefore") : null),
    });
    if (next === null) return;
    await run({ op: "rename", key: tab.key, newKey: next }, tr("redis.renameThisKey"), () => {
      const conns = useConnections.getState();
      conns.renameKey(tab.connId, tab.db, tab.key, next);
      patchTab(tab.id, { key: next, title: next.length > 40 ? `…${next.slice(-38)}` : next });
    });
  };

  const setTtl = async () => {
    if (stuck(tab.id)) return;
    const current = info && info.ttl > 0 ? String(info.ttl) : "";
    const value = await promptText({
      title: tr("redis.setExpiry"),
      message: tr("redis.secondsEmptyMeansKeepForever"),
      label: tr("redis.ttlSeconds"),
      initial: current,
      placeholder: tr("redis.noExpiry"),
      confirmLabel: tr("redis.set"),
      presets: [
        { label: tr("redis.noExpiry"), value: "" },
        { label: tr("redis.n1Minute"), value: "60" },
        { label: tr("redis.n1Hour"), value: "3600" },
        { label: tr("redis.n1Day"), value: "86400" },
        { label: tr("redis.n7Days"), value: "604800" },
      ],
      validate: (v) => (v === "" || /^\d+$/.test(v.trim()) && Number(v) > 0 ? null : tr("redis.enterPositiveWholeNumberSeconds")),
    });
    if (value === null) return;
    const seconds = value.trim() === "" ? null : Number(value.trim());
    await run({ op: "expire", key: tab.key, seconds }, seconds === null ? tr("redis.removeExpiry") : tr("redis.setExpiryTooltip"), refresh);
  };

  const remove = async () => {
    if (stuck(tab.id)) return;
    const ok = await confirmAction({
      title: tr("sidebar.deleteKeyTitle"),
      message: tr("sidebar.deleteKeyDbCantUndone", { db: tab.db }),
      detail: bytesText(tab.key),
      confirmLabel: tr("users.deleteVerb"),
      tone: prod ? "prod" : "danger",
    });
    if (!ok) return;
    try {
      await useTabs.getState().session(tab.id, (sid) => api.redisWrite(sid, tabSeen(tab), tab.db, { op: "delete", keys: [tab.key] }));
    } catch (e) {
      if (toDbError(e).code === "BACKUP_NOT_RUN") return;
      setError(toDbError(e));
      return;
    }
    const conns = useConnections.getState();
    conns.dropKey(tab.connId, tab.db, tab.key);
    void conns.refreshRedisCounts(tab.connId);
    void closeTab(tab.id);
  };

  const type = info?.keyType;
  const t = type ? typeInfo(type) : null;
  const keyFacts = info
    ? [
        info.length != null ? `${formatCount(info.length)} ${UNIT[info.keyType] ?? tr("redis.items")}` : null,
        info.memory != null ? tr("redis.memory", { memory: formatBytes(info.memory) }) : null,
        info.encoding ? tr("redis.encoding", { encoding: info.encoding }) : null,
        info.slot != null ? `slot ${info.slot}${info.node ? ` · ${info.node}` : ""}` : null,
      ]
        .filter(Boolean)
        .join(" · ")
    : "";

  return (
    <div className="flex h-full min-h-0 flex-col">
      <Toolbar prod={prod} className="px-3">
        {t && (
          <span
            className="shrink-0 rounded-[3px] px-1.5 text-[10px] leading-[16px] font-semibold tracking-wide"
            style={{ color: t.color, background: `${t.color}1c` }}
          >
            {t.label}
          </span>
        )}
        <span
          className={cn("selectable text-[13px] font-medium", NAME, isHex(tab.key) && "font-mono text-xs")}
          title={bytesText(tab.key)}
          data-tb-keep=""
        >
          {bytesText(tab.key)}
        </span>
        <Button variant="ghost" size="icon-sm" title={tr("sidebar.refresh")} onClick={refresh} disabled={loading}>
          {loading ? <Loader2 className="animate-spin" /> : <RefreshCw />}
        </Button>
        {info && info.keyType !== "none" && (
          <>
            <Button variant="ghost" size="sm" blocked={blocked} onClick={() => void setTtl()} title={tr("redis.setRemoveExpiry")}>
              <Clock />
              <span className={cn(info.ttl >= 0 && "text-warning")}>TTL {ttlText(info.ttl)}</span>
            </Button>
            {!isHex(tab.key) && (
              <Button variant="ghost" size="sm" blocked={blocked} onClick={() => void rename()} title={tr("redis.renameDoesntOverwriteExistingTarget")}>
                <PencilLine />
                <TbText>{tr("library.rename")}</TbText>
              </Button>
            )}
            <Button variant="ghost" size="sm" blocked={blocked} onClick={() => void remove()} title={tr("redis.deleteKey")}>
              <Trash2 />
              <TbText>{tr("users.deleteVerb")}</TbText>
            </Button>
          </>
        )}
        <div className="ml-auto flex min-w-0 items-center gap-3 text-xs text-muted-foreground">
          {prod && <ProdBadge />}
          {info && info.keyType !== "none" && (
            <span className="truncate tabular-nums" title={keyFacts}>
              {keyFacts}
            </span>
          )}
          {info?.slot == null && <span className="shrink-0">db{tab.db}</span>}
        </div>
      </Toolbar>

      <div className="relative min-h-0 flex-1">
        {error ? (
          <ErrorPanel error={error} />
        ) : !info ? (
          <div className="flex h-full items-center justify-center text-xs text-muted-foreground">
            <Loader2 className="mr-1.5 size-3.5 animate-spin" /> {tr("sidebar.loading")}</div>
        ) : info.keyType === "none" ? (
          <div className="flex h-full flex-col items-center justify-center gap-3 text-[13px] text-muted-foreground">
            {tr("redis.keyNoLongerExistsMay")}<Button variant="secondary" onClick={() => void closeTab(tab.id)}>
              {tr("redis.closeTab")}</Button>
          </div>
        ) : info.keyType === "string" ? (
          <StringValue key={version} tab={tab} onSaved={refresh} />
        ) : ["hash", "list", "set", "zset", "stream"].includes(info.keyType) ? (
          <CollectionValue key={version} tab={tab} type={info.keyType as Collection} total={info.length ?? null} onChanged={() => void loadInfo()} />
        ) : (
          <div className="flex h-full items-center justify-center px-8 text-center text-[13px] text-muted-foreground">
            {tr("redis.viewingKeysIsntSupportedYet", { keyType: info.keyType })}</div>
        )}
      </div>
    </div>
  );
}

// ---- string ----------------------------------------------------------------------------

function StringValue({ tab, onSaved }: { tab: RedisKeyTab; onSaved: () => void }) {
  const [original, setOriginal] = useState<{ value: KvBytes; total: number; truncated: boolean } | null>(null);
  const [edit, setEdit] = useState<EditorValue | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const write = useWriter(tab);
  const blocked = useBlocked(tab);
  const { session, patchTab } = useTabs.getState();

  useEffect(() => {
    void session(tab.id, (sid) => api.redisRead(sid, tab.db, tab.key, { type: "string" }), { retryRead: true })
      .then((page) => {
        if (page.type !== "string") return;
        setOriginal(page);
        setEdit(toEditor(page.value));
        patchTab(tab.id, { status: { text: `${formatBytes(page.total)}${page.truncated ? tr("redis.onlyBeginningLoaded") : ""}` } });
      })
      .catch((e) => setError(toDbError(e).message));
  }, [session, patchTab, tab.id, tab.db, tab.key]);

  const dirty = useMemo(() => {
    if (!original || !edit) return false;
    // JSON mode shows the value re-formatted; that alone is not a change worth saving.
    if (sameEditor(edit, toEditor(original.value))) return false;
    try {
      return bytesId(fromEditor(edit)) !== bytesId(original.value);
    } catch {
      return true;
    }
  }, [original, edit]);
  // The line above the tab says how much 刷新 would lose.
  useEffect(() => {
    patchTab(tab.id, { draft: dirty });
    return () => patchTab(tab.id, { draft: false });
  }, [dirty, patchTab, tab.id]);
  useLocalDraft(dirty, tr("redis.draftLabel", { key: bytesText(tab.key) }));

  const save = async () => {
    if (!edit || !original) return;
    let value: KvBytes;
    try {
      value = fromEditor(edit);
    } catch (e) {
      setError((e as Error).message);
      return;
    }
    setSaving(true);
    setError(null);
    try {
      if (await write({ op: "setString", key: tab.key, value, keepTtl: true }, tr("redis.saveValue"))) onSaved();
    } catch (e) {
      setError(toDbError(e).message);
    } finally {
      setSaving(false);
    }
  };

  // ⌘S saves like the button: only a changed value, and not while one save runs.
  const saveRef = useRef(save);
  saveRef.current = save;
  const canSave = dirty && !saving;
  useEffect(
    () =>
      registerTabSave(tab.id, () => {
        if (blocked) useUi.getState().showHint(blocked);
        else if (canSave) void saveRef.current();
      }),
    [tab.id, blocked, canSave],
  );

  if (!original || !edit) {
    return error ? (
      <ErrorPanel error={{ kind: "query", message: error }} />
    ) : (
      <div className="flex h-full items-center justify-center text-xs text-muted-foreground">
        <Loader2 className="mr-1.5 size-3.5 animate-spin" /> {tr("sidebar.loading")}</div>
    );
  }

  if (original.truncated) {
    return (
      <div className="flex h-full min-h-0 flex-col p-3">
        <div className="mb-2 rounded-md bg-warning/10 px-2.5 py-1.5 text-xs text-warning">
          {tr("redis.valueTooBigOnlyFirst", { total: formatBytes(original.total), size: formatBytes(isHex(original.value) ? original.value.hex.length / 2 : original.value.length) })}</div>
        <textarea
          readOnly
          value={isHex(original.value) ? hexDump(original.value.hex) : original.value}
          className="selectable min-h-0 w-full flex-1 resize-none rounded-md border border-input-border bg-muted px-2.5 py-2 font-mono text-[12px]"
        />
      </div>
    );
  }

  return (
    <div className="flex h-full min-h-0 flex-col p-3">
      <ValueEditor value={edit} onChange={setEdit} className="flex-1" />
      <div className="mt-2 flex shrink-0 items-center gap-2">
        {error && <span className="min-w-0 truncate text-xs text-destructive">{error}</span>}
        <span className="ml-auto text-xs text-faint-foreground">{tr("redis.keepCurrentTTLWhenSaving")}</span>
        <Button variant="secondary" size="sm" disabled={!dirty} onClick={() => setEdit(toEditor(original.value))}>
          <Undo2 />
          {tr("redis.revert")}</Button>
        <Button size="sm" blocked={blocked} disabled={!dirty || saving} onClick={() => void save()}>
          {saving ? <Loader2 className="animate-spin" /> : <Save />}
          {tr("tabs.save")}</Button>
      </div>
    </div>
  );
}

// ---- hash / list / set / zset / stream --------------------------------------------------

function entryId(e: Entry): string {
  switch (e.type) {
    case "hash":
      return bytesId(e.field);
    case "list":
      return `#${e.index}`;
    case "set":
    case "zset":
      return bytesId(e.member);
    case "stream":
      return e.id;
  }
}

function columnsFor(type: Collection): ColumnMeta[] {
  const c = (name: string, kind: ColumnMeta["kind"] = "text"): ColumnMeta => ({ name, typeName: "", kind });
  switch (type) {
    case "hash":
      return [c("field"), c("value")];
    case "list":
      return [c("index", "number"), c("value")];
    case "set":
      return [c("member")];
    case "zset":
      return [c("member"), c("score", "number")];
    case "stream":
      return [c("id", "other"), c("fields", "json")];
  }
}

function rowFor(e: Entry): Cell[] {
  switch (e.type) {
    case "hash":
      return [bytesCell(e.field), bytesCell(e.value)];
    case "list":
      return [String(e.index), bytesCell(e.value)];
    case "set":
      return [bytesCell(e.member)];
    case "zset":
      return [bytesCell(e.member), e.score];
    case "stream":
      return [e.id, e.fields.map((f) => `${bytesText(f.field)}=${bytesText(f.value)}`).join("  ")];
  }
}

function CollectionValue({
  tab,
  type,
  total,
  onChanged,
}: {
  tab: RedisKeyTab;
  type: Collection;
  total: number | null;
  onChanged: () => void;
}) {
  const [entries, setEntries] = useState<Entry[]>([]);
  /** SCAN cursor (hash / set), next offset (list / zset) or last id (stream); null = done. */
  const [next, setNext] = useState<string | null>("start");
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<DbError | null>(null);
  const [selected, setSelected] = useState<number | null>(null);
  const [adding, setAdding] = useState(false);
  const [pattern, setPattern] = useState("");
  const [applied, setApplied] = useState("");
  const write = useWriter(tab);
  const blocked = useBlocked(tab);
  const { session, patchTab } = useTabs.getState();
  const seq = useRef(0);
  const seen = useRef(new Set<string>());

  const load = useCallback(
    async (reset: boolean, match = applied) => {
      const my = ++seq.current;
      const from = reset ? "start" : next;
      if (from === null || stuck(tab.id)) return;
      setLoading(true);
      try {
        const scanCursor = from === "start" ? null : from;
        const offset = from === "start" ? 0 : Number(from);
        const page = await session(
          tab.id,
          (sid) =>
            api.redisRead(
              sid,
              tab.db,
              tab.key,
              type === "hash" || type === "set"
                ? { type, cursor: scanCursor, count: PAGE, pattern: match || null }
                : type === "stream"
                  ? { type, after: scanCursor, count: PAGE }
                  : { type, offset, count: PAGE },
            ),
          { retryRead: true },
        );
        if (my !== seq.current) return;
        let got: Entry[] = [];
        let more: string | null = null;
        switch (page.type) {
          case "hash":
            got = page.entries.map((e) => ({ type: "hash", field: e.field, value: e.value }));
            more = page.cursor === "0" ? null : page.cursor;
            break;
          case "set":
            got = page.members.map((m) => ({ type: "set", member: m }));
            more = page.cursor === "0" ? null : page.cursor;
            break;
          case "list":
            got = page.items.map((v, i) => ({ type: "list", index: page.offset + i, value: v }));
            more = page.items.length === PAGE ? String(page.offset + PAGE) : null;
            break;
          case "zset":
            got = page.members.map((m) => ({ type: "zset", member: m.member, score: m.score }));
            more = page.members.length === PAGE ? String(page.offset + PAGE) : null;
            break;
          case "stream":
            got = page.entries.map((e) => ({ type: "stream", id: e.id, fields: e.fields }));
            more = page.next ?? null;
            break;
        }
        // SCAN may return an element twice; keep the first.
        if (reset) seen.current = new Set();
        const fresh = got.filter((e) => {
          const id = entryId(e);
          if (seen.current.has(id)) return false;
          seen.current.add(id);
          return true;
        });
        setEntries((prev) => (reset ? fresh : prev.concat(fresh)));
        setNext(more);
        setError(null);
        if (reset) setSelected(null);
      } catch (e) {
        const err = toDbError(e);
        // Changed while it was read: what is loaded stays to look at.
        if (my === seq.current && !(err.code === "CONNECTION_CHANGED" && seen.current.size > 0)) setError(err);
      } finally {
        if (my === seq.current) setLoading(false);
      }
    },
    [applied, next, session, tab.id, tab.db, tab.key, type],
  );

  useEffect(() => {
    void load(true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    const loaded = tr("redis.loaded", { entriesCount: formatCount(entries.length), total: total !== null && !applied ? ` / ${formatCount(total)}` : "", UNIT: UNIT[type] });
    patchTab(tab.id, { busy: loading, status: { text: loading ? tr("common.loading") : loaded } });
  }, [entries.length, total, applied, loading, type, patchTab, tab.id]);

  const result: QueryResult = useMemo(
    () => ({
      columns: columnsFor(type),
      rows: entries.map(rowFor),
      hasMore: next !== null,
      rowsAffected: null,
      isQuery: true,
      elapsedMs: 0,
    }),
    [entries, next, type],
  );

  const current = selected !== null ? (entries[selected] ?? null) : null;
  const scannable = type === "hash" || type === "set";

  /** Runs a write and updates the loaded entries without reloading everything. */
  const apply = async (op: WriteOp, what: string, update: (list: Entry[]) => Entry[] | "reload") => {
    try {
      if (!(await write(op, what))) return false;
    } catch (e) {
      await confirmAction({ title: tr("redis.operationFailed"), message: toDbError(e).message, confirmLabel: tr("common.close") });
      return false;
    }
    const next = update(entries);
    if (next === "reload") void load(true);
    else {
      seen.current = new Set(next.map(entryId));
      setEntries(next);
    }
    onChanged();
    return true;
  };

  const removeCurrent = async () => {
    if (!current || stuck(tab.id)) return;
    const label =
      current.type === "hash"
        ? tr("redis.field", { field: bytesText(current.field) })
        : current.type === "list"
          ? tr("redis.element", { index: current.index })
          : current.type === "stream"
            ? tr("redis.message", { id: current.id })
            : tr("redis.memberMember", { member: bytesText(current.member) });
    const prod = useConnections.getState().getConfig(tab.connId)?.environment === "prod";
    const ok = await confirmAction({
      title: tr("users.deleteVerb"),
      message: tr("redis.delete", { label }),
      detail: bytesText(tab.key),
      confirmLabel: tr("users.deleteVerb"),
      tone: prod ? "prod" : "danger",
    });
    if (!ok) return;
    const id = entryId(current);
    const drop = (list: Entry[]) => list.filter((e) => entryId(e) !== id);
    let op: WriteOp;
    switch (current.type) {
      case "hash":
        op = { op: "hashDelete", key: tab.key, fields: [current.field] };
        break;
      case "list":
        op = { op: "listRemoveAt", key: tab.key, index: current.index };
        break;
      case "set":
        op = { op: "setRemove", key: tab.key, members: [current.member] };
        break;
      case "zset":
        op = { op: "zsetRemove", key: tab.key, members: [current.member] };
        break;
      case "stream":
        op = { op: "streamDelete", key: tab.key, ids: [current.id] };
        break;
    }
    // Production writes are confirmed above already (same dialog).
    try {
      await session(tab.id, (sid) => api.redisWrite(sid, tabSeen(tab), tab.db, op));
    } catch (e) {
      if (toDbError(e).code === "BACKUP_NOT_RUN") return;
      await confirmAction({ title: tr("redis.deleteFailed"), message: toDbError(e).message, confirmLabel: tr("common.close") });
      return;
    }
    if (current.type === "list") void load(true);
    else {
      const list = drop(entries);
      seen.current = new Set(list.map(entryId));
      setEntries(list);
    }
    setSelected(null);
    onChanged();
  };

  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex h-8 shrink-0 items-center gap-2 border-b border-border px-3 text-xs text-muted-foreground">
        {scannable && (
          <form
            className="relative flex items-center"
            onSubmit={(e) => {
              e.preventDefault();
              setApplied(pattern);
              void load(true, pattern);
            }}
          >
            <Search className="pointer-events-none absolute left-2 size-3 text-faint-foreground" />
            <input
              value={pattern}
              onChange={(e) => setPattern(e.target.value)}
              spellCheck={false}
              placeholder={type === "hash" ? tr("redis.matchFieldNamesEG") : tr("redis.matchMembersEGExample")}
              className="h-6 w-56 rounded-md border border-input-border bg-input pr-2 pl-6 font-mono text-[11.5px] text-foreground placeholder:font-sans placeholder:text-faint-foreground focus:border-primary"
            />
            {applied && (
              <button
                type="button"
                title={tr("sidebar.clear")}
                className="absolute right-1.5 text-faint-foreground hover:text-foreground"
                onClick={() => {
                  setPattern("");
                  setApplied("");
                  void load(true, "");
                }}
              >
                <X className="size-3" />
              </button>
            )}
          </form>
        )}
        <span className="tabular-nums">
          {tr("redis.loaded", { entriesCount: formatCount(entries.length), total: total !== null && !applied && ` / ${formatCount(total)}`, UNIT: UNIT[type] })}
        </span>
        {next !== null && (
          <Button variant="ghost" size="sm" disabled={loading} onClick={() => void load(false)}>
            {loading && <Loader2 className="animate-spin" />}
            {tr("sidebar.loadMore")}</Button>
        )}
        {loading && next === null && <Loader2 className="size-3 animate-spin" />}
        {type !== "stream" && (
          <Button
            variant="ghost"
            size="sm"
            className="ml-auto"
            blocked={blocked}
            onClick={() => {
              setSelected(null);
              setAdding(true);
            }}
          >
            <Plus />
            {type === "hash" ? tr("redis.addField") : type === "list" ? tr("redis.addElement") : tr("redis.addMember")}
          </Button>
        )}
      </div>

      {error ? (
        <ErrorPanel error={error} />
      ) : (
        <Group orientation="vertical" className="min-h-0 flex-1">
          <Panel minSize={80}>
            <div className="relative h-full">
              {entries.length === 0 && !loading ? (
                <div className="flex h-full items-center justify-center text-xs text-muted-foreground">
                  {applied ? tr("redis.noMatchingElements") : tr("redis.empty")}
                </div>
              ) : (
                <ResultGrid
                  result={result}
                  rowOffset={0}
                  onSelectRow={(r) => {
                    setSelected(r);
                    if (r !== null) setAdding(false);
                  }}
                />
              )}
            </div>
          </Panel>
          {(current || adding) && (
            <>
              <Separator className="resize-handle" />
              <Panel defaultSize="38%" minSize={120}>
                <EntryEditor
                  key={adding ? "add" : current ? entryId(current) : ""}
                  tabId={tab.id}
                  type={type}
                  entry={adding ? null : current}
                  blocked={blocked}
                  onCancel={() => {
                    setAdding(false);
                    setSelected(null);
                  }}
                  onDelete={() => void removeCurrent()}
                  onSave={async (v) => {
                    const ok = await saveEntry(v);
                    if (ok) setAdding(false);
                    return ok;
                  }}
                />
              </Panel>
            </>
          )}
        </Group>
      )}
    </div>
  );

  async function saveEntry(v: EntryValues): Promise<boolean> {
    const old = adding ? null : current;
    switch (type) {
      case "hash": {
        const field = v.field!;
        const value = v.value!;
        const renamed = old?.type === "hash" && bytesId(old.field) !== bytesId(field) ? old.field : null;
        return apply(
          { op: "hashSet", key: tab.key, field, value, oldField: renamed },
          adding ? tr("redis.addThisField") : tr("redis.saveField"),
          (list) => {
            const without = renamed ? list.filter((e) => entryId(e) !== bytesId(renamed)) : list;
            const at = without.findIndex((e) => e.type === "hash" && bytesId(e.field) === bytesId(field));
            const entry: Entry = { type: "hash", field, value };
            if (at >= 0) return without.map((e, i) => (i === at ? entry : e));
            return [entry, ...without];
          },
        );
      }
      case "list": {
        if (old?.type === "list") {
          return apply({ op: "listSet", key: tab.key, index: old.index, value: v.value! }, tr("redis.saveElement"), (list) =>
            list.map((e) => (e.type === "list" && e.index === old.index ? { ...e, value: v.value! } : e)),
          );
        }
        return apply(
          { op: "listPush", key: tab.key, values: [v.value!], head: v.head ?? false },
          v.head ? tr("redis.addElementHead") : tr("redis.addElementTail"),
          () => "reload",
        );
      }
      case "set": {
        const member = v.member!;
        const renamed = old?.type === "set" && bytesId(old.member) !== bytesId(member) ? old.member : null;
        return apply(
          { op: "setAdd", key: tab.key, member, oldMember: renamed },
          adding ? tr("redis.addThisMember") : tr("redis.changeMember"),
          (list) => {
            const without = list.filter((e) => !(renamed && entryId(e) === bytesId(renamed)));
            if (without.some((e) => entryId(e) === bytesId(member))) return without;
            return [{ type: "set", member }, ...without];
          },
        );
      }
      case "zset": {
        const member = v.member!;
        const renamed = old?.type === "zset" && bytesId(old.member) !== bytesId(member) ? old.member : null;
        return apply(
          { op: "zsetAdd", key: tab.key, member, score: v.score!.trim(), oldMember: renamed },
          adding ? tr("redis.addThisMember") : tr("redis.changeMember"),
          () => "reload",
        );
      }
      default:
        return false;
    }
  }
}

interface EntryValues {
  field?: KvBytes;
  value?: KvBytes;
  member?: KvBytes;
  score?: string;
  head?: boolean;
}

/** Bottom panel: edit the selected element, or add a new one. */
function EntryEditor({
  tabId,
  type,
  entry,
  blocked,
  onSave,
  onDelete,
  onCancel,
}: {
  tabId: string;
  type: Collection;
  entry: Entry | null;
  blocked: string | null;
  onSave: (v: EntryValues) => Promise<boolean>;
  onDelete: () => void;
  onCancel: () => void;
}) {
  const initialMain: KvBytes =
    entry?.type === "hash" || entry?.type === "list"
      ? entry.value
      : entry?.type === "set" || entry?.type === "zset"
        ? entry.member
        : "";
  const [field, setField] = useState<EditorValue>(() =>
    toEditor(entry?.type === "hash" ? entry.field : "", false),
  );
  const [initialEditor] = useState<EditorValue>(() => toEditor(initialMain));
  const [main, setMain] = useState<EditorValue>(initialEditor);
  const [score, setScore] = useState(entry?.type === "zset" ? entry.score : "0");
  const [head, setHead] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  // ⌘S saves (or adds) like the button; a stream message can't be edited here.
  const saveRef = useRef<() => Promise<void>>(async () => {});
  const editable = entry?.type !== "stream";
  useEffect(
    () =>
      editable
        ? registerTabSave(tabId, () => {
            if (blocked) useUi.getState().showHint(blocked);
            else if (!saving) void saveRef.current();
          })
        : undefined,
    [tabId, blocked, saving, editable],
  );

  if (entry?.type === "stream") {
    return (
      <div className="flex h-full min-h-0 flex-col px-3 py-2">
        <div className="flex h-6 shrink-0 items-center gap-2 text-xs">
          <span className="font-medium">{tr("redis.messageId", { id: entry.id })}</span>
          <span className="text-muted-foreground">{tr("redis.fieldscount", { fieldsCount: entry.fields.length })}</span>
          <Button variant="ghost" size="sm" className="ml-auto" blocked={blocked} onClick={onDelete}>
            <Trash2 />
            {tr("redis.deleteMessage")}</Button>
          <Button variant="ghost" size="icon-sm" title={tr("common.close")} onClick={onCancel}>
            <X />
          </Button>
        </div>
        <div className="selectable mt-1 min-h-0 flex-1 overflow-auto rounded-md border border-border font-mono text-[12px]">
          {entry.fields.map((f, i) => (
            <div key={i} className="flex gap-3 border-b border-border/60 px-2.5 py-1 last:border-0">
              <span className="w-40 shrink-0 truncate text-muted-foreground">{bytesText(f.field)}</span>
              <span className="min-w-0 break-all whitespace-pre-wrap">{bytesText(f.value)}</span>
            </div>
          ))}
        </div>
      </div>
    );
  }

  const save = async () => {
    let v: EntryValues;
    try {
      // An untouched value keeps its exact bytes instead of the JSON view's compacted form.
      const value = entry && sameEditor(main, initialEditor) ? initialMain : fromEditor(main);
      if (type === "hash") {
        const f = fromEditor(field);
        if (f === "") throw new Error(tr("redis.fieldNameCantEmpty"));
        v = { field: f, value };
      } else if (type === "list") v = { value, head };
      else if (type === "set") v = { member: value };
      else {
        if (!/^\s*[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?\s*$|^\s*[+-]?inf\s*$/i.test(score)) throw new Error(tr("redis.scoreMustNumber"));
        v = { member: value, score };
      }
    } catch (e) {
      setError((e as Error).message);
      return;
    }
    setSaving(true);
    setError(null);
    try {
      await onSave(v);
    } finally {
      setSaving(false);
    }
  };
  saveRef.current = save;

  const title = entry
    ? entry.type === "hash"
      ? tr("redis.editField")
      : entry.type === "list"
        ? tr("redis.editElement", { index: entry.index })
        : tr("redis.editMember")
    : type === "hash"
      ? tr("redis.addField")
      : type === "list"
        ? tr("redis.addElement")
        : tr("redis.addMember");

  return (
    <div className="flex h-full min-h-0 flex-col px-3 py-2">
      <div className="flex h-6 shrink-0 items-center gap-2 text-xs">
        <span className="font-medium">{title}</span>
        {type === "list" && !entry && (
          <div className="inline-flex h-5 rounded-[5px] border border-input-border bg-muted p-px">
            {(
              [
                [false, tr("redis.addTailRPUSH")],
                [true, tr("redis.addHeadLPUSH")],
              ] as const
            ).map(([h, label]) => (
              <button
                key={label}
                onClick={() => setHead(h)}
                className={cn(
                  "rounded-[4px] px-1.5 text-[10.5px] leading-[16px] text-muted-foreground",
                  head === h && "bg-input text-foreground shadow-[0_0.5px_2px_rgba(0,0,0,0.15)]",
                )}
              >
                {label}
              </button>
            ))}
          </div>
        )}
        {error && <span className="min-w-0 truncate text-destructive">{error}</span>}
        <div className="ml-auto flex items-center gap-1">
          {entry && (
            <Button variant="ghost" size="sm" blocked={blocked} onClick={onDelete}>
              <Trash2 />
              {tr("users.deleteVerb")}</Button>
          )}
          <Button size="sm" blocked={blocked} disabled={saving} onClick={() => void save()}>
            {saving ? <Loader2 className="animate-spin" /> : <Save />}
            {entry ? tr("tabs.save") : tr("common.add")}
          </Button>
          <Button variant="ghost" size="icon-sm" title={tr("common.close")} onClick={onCancel}>
            <X />
          </Button>
        </div>
      </div>
      <div className="mt-1 flex min-h-0 flex-1 gap-3">
        {type === "hash" && (
          <div className="flex w-[32%] min-w-40 flex-col">
            <span className="text-[11px] text-muted-foreground">{tr("transfer.field")}</span>
            <ValueEditor value={field} onChange={setField} className="flex-1" compactMode label={tr("transfer.field")} />
          </div>
        )}
        <div className="flex min-w-0 flex-1 flex-col">
          <span className="text-[11px] text-muted-foreground">{type === "hash" || type === "list" ? tr("design.value") : tr("redis.member")}</span>
          <ValueEditor
            value={main}
            onChange={setMain}
            className="flex-1"
            compactMode
            autoFocus={!entry}
            label={type === "hash" || type === "list" ? tr("design.value") : tr("redis.member")}
          />
        </div>
        {type === "zset" && (
          <label className="flex w-32 flex-col">
            <span className="text-[11px] text-muted-foreground">{tr("redis.score")}</span>
            <input
              value={score}
              onChange={(e) => setScore(e.target.value)}
              spellCheck={false}
              className="mt-7 h-7 rounded-md border border-input-border bg-input px-2 font-mono text-[12px] focus:border-primary"
            />
          </label>
        )}
      </div>
    </div>
  );
}
