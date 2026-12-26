// 用户和权限: users and roles of a connection, their attributes, role membership, a privilege
// matrix and what they can finally do (direct or through which role). Edits pile up like in
// the table designer; 预览 SQL shows them (passwords as ***), 执行 runs them after a confirm
// (production: type the database name). One tab per connection, on a connection of its own.
// Loaded the first time it opens.
import { writeText } from "@/lib/clipboard";
import {
  AlertTriangle,
  Check,
  CircleUser,
  Copy,
  FileCode2,
  KeyRound,
  Loader2,
  PencilLine,
  Lock,
  Play,
  Plus,
  RefreshCw,
  Search,
  ShieldCheck,
  Trash2,
  Undo2,
  UserPlus,
  Users,
  X,
} from "lucide-react";
import { type ReactNode, useCallback, useEffect, useMemo, useRef, useState } from "react";

import { Banner } from "@/components/schemaDiff/shared";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Input } from "@/components/ui/input";
import { TbAlt, TbHide, TbText, Toolbar } from "@/components/ui/toolbar";
import { toDbError } from "@/lib/api";
import { registerTabActions } from "@/lib/commands";
import type { DbError, DbKind } from "@/lib/types";
import {
  type Attrs,
  type Change,
  type CreateDraft,
  type DbObject,
  summarizeChange,
  diffAttrs,
  dropChangesConfirm,
  type Effective,
  EMPTY_PENDING,
  filterEffective,
  filterPrincipals,
  generatePassword,
  groupByObject,
  hasRoles,
  keyId,
  type Membership,
  type MongoPrivilege,
  MONGO_MECHANISMS,
  MYSQL_PLUGINS,
  type Notice,
  type ObjectCatalog,
  objKey,
  NATURAL,
  objLabel,
  PG_DEFAULT_OBJECT_TYPES,
  PG_DEFAULT_PRIVS,
  type Pending,
  changeCountText,
  pendingCount,
  type Principal,
  type PrincipalKey,
  principalWord,
  rebase,
  redisWarnings,
  renameBlocked,
  setMember,
  splitRules,
  toChanges,
  type UserList,
  usersApi,
  type UsersOpened,
  viaLabel,
} from "@/lib/users";
import { useMoved } from "@/lib/useMoved";
import { cn } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { type UsersTab, usersHooks, useTabs } from "@/stores/tabs";

import { askNewPrincipal, revealPassword, showDrop, showPlan, showResult, UsersDialogs } from "./dialogs";
import { PrivilegeMatrix } from "./PrivilegeMatrix";
import { tr } from "@/i18n";

/** Tab id → its users page connection, so closing the tab closes it. */
const pages = new Map<string, string>();
usersHooks.close = (tabId) => {
  const id = pages.get(tabId);
  pages.delete(tabId);
  if (id) void usersApi.close(id).catch(() => {});
};

type Page = "basic" | "members" | "privs" | "effective";

function copy(text: string) {
  void writeText(text).catch(() => navigator.clipboard?.writeText(text));
}

function Notices({ notices }: { notices: Notice[] }) {
  return (
    <>
      {notices.map((n, i) => (
        <Banner key={`${n.scope}-${i}`} tone="warning">
          <span className="font-medium">{tr("users.messageStop", { message: n.message })}</span>
          {n.hint && <span className="ml-1 opacity-90">{n.hint}</span>}
        </Banner>
      ))}
    </>
  );
}

function ErrorBox({ error, onRetry }: { error: DbError; onRetry?: () => void }) {
  return (
    <div className="m-4 rounded-md border border-destructive/40 bg-destructive/5 px-3 py-2 text-[12.5px]">
      <div className="flex items-center gap-1.5 text-destructive">
        <AlertTriangle className="size-3.5" />
        {error.message}
      </div>
      {error.hint && <div className="mt-1 text-muted-foreground">{error.hint}</div>}
      {onRetry && (
        <Button size="sm" variant="secondary" className="mt-2" onClick={onRetry}>
          {tr("common.retry")}</Button>
      )}
    </div>
  );
}

/** A principal on screen: from the server, or a new one not yet created. */
interface Shown {
  p: Principal;
  draft: CreateDraft | null;
}

export default function UsersTabView({ tab, active }: { tab: UsersTab; active: boolean }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === tab.connId));
  const connState = useConnections((s) => s.status[tab.connId]?.state ?? "idle");
  const patchTab = useTabs((s) => s.patchTab);
  const kind: DbKind = cfg?.kind ?? "postgres";
  const prod = cfg?.environment === "prod";

  const [opened, setOpened] = useState<UsersOpened | null>(null);
  const [openError, setOpenError] = useState<DbError | null>(null);
  const [list, setList] = useState<UserList | null>(null);
  const [listError, setListError] = useState<DbError | null>(null);
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState(false);
  const [search, setSearch] = useState("");
  const [showSystem, setShowSystem] = useState(false);
  const [selected, setSelected] = useState<string | null>(null);
  const [page, setPage] = useState<Page>("basic");
  const [pending, setPending] = useState<Pending>(EMPTY_PENDING);
  const [catalogs, setCatalogs] = useState<Record<string, ObjectCatalog | undefined>>({});
  const [catalogDb, setCatalogDb] = useState<string | null>(null);
  const [catalogLoading, setCatalogLoading] = useState(false);
  const [catalogError, setCatalogError] = useState<DbError | null>(null);
  const [expanded, setExpanded] = useState<Record<string, string[] | undefined>>({});
  const [loadingColumns, setLoadingColumns] = useState<Set<string>>(new Set());
  const [effective, setEffective] = useState<Record<string, Effective | undefined>>({});
  // Per key (principal | database): a refresh or a quick switch must not leave the next principal unloaded.
  const [effectiveError, setEffectiveError] = useState<{ key: string; error: DbError } | null>(null);
  const [effectiveLoading, setEffectiveLoading] = useState<string | null>(null);
  const [flash, setFlash] = useState<string | null>(null);

  // ---- Connection of its own ------------------------------------------------------------
  const [attempt, setAttempt] = useState(0);
  // Which settings what is on the page comes from; the changes waiting on it are for them only.
  const shownFrom = useRef<string | null>(null);
  const waiting = useRef(0);
  const [droppedText, setDroppedText] = useState<string | null>(null);
  const moved = useMoved(opened?.id, usersApi.moved);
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
        const o = await usersApi.open(tab.connId);
        if (cancelled) {
          void usersApi.close(o.id).catch(() => {});
          return;
        }
        id = o.id;
        pages.set(tab.id, o.id);
        if (shownFrom.current !== null && shownFrom.current !== o.connection) {
          setDroppedText(waiting.current ? tr("users.connectionChangedDropped", { count: waiting.current }) : null);
          setPending(EMPTY_PENDING);
          setList(null);
          setListError(null);
          setCatalogs({});
          setCatalogError(null);
          setExpanded({});
          setEffective({});
          setEffectiveError(null);
          setSelected(null);
        }
        shownFrom.current = o.connection;
        setOpened(o);
        setCatalogDb(o.kind === "postgres" ? o.database : o.kind === "mysql" ? o.database : null);
      } catch (e) {
        if (!cancelled) setOpenError(toDbError(e));
      }
    })();
    return () => {
      cancelled = true;
      if (id) {
        pages.delete(tab.id);
        void usersApi.close(id).catch(() => {});
      }
      setOpened(null);
    };
  }, [tab.connId, tab.id, attempt]);

  const wasConnected = useRef(false);
  useEffect(() => {
    if (connState === "connected") wasConnected.current = true;
    else if (connState === "idle" && wasConnected.current && opened) {
      wasConnected.current = false;
      pages.delete(tab.id);
      void usersApi.close(opened.id).catch(() => {});
      setOpened(null);
      setOpenError({ kind: "connection", message: tr("users.connectionWasLost") });
    }
  }, [connState, opened, tab.id]);

  // ---- Loading ------------------------------------------------------------------------------
  // Request → painted, as the user waits for it (the server time is in the result itself).
  const [shownMs, setShownMs] = useState<Record<string, number>>({});
  const markShown = useCallback((key: string, t0: number) => {
    requestAnimationFrame(() => setTimeout(() => setShownMs((c) => ({ ...c, [key]: performance.now() - t0 })), 0));
  }, []);

  const loadList = useCallback(async () => {
    if (!opened) return null;
    setLoading(true);
    try {
      const t0 = performance.now();
      const l = await usersApi.list(opened.id);
      setList(l);
      markShown("list", t0);
      setListError(null);
      return l;
    } catch (e) {
      setListError(toDbError(e));
      return null;
    } finally {
      setLoading(false);
    }
  }, [opened, markShown]);

  useEffect(() => {
    if (opened) void loadList();
  }, [opened, loadList]);

  const catKey = catalogDb ?? "";
  const catalog = catalogs[catKey];
  const loadCatalog = useCallback(
    async (db: string | null) => {
      if (!opened || kind === "redis") return null;
      setCatalogLoading(true);
      try {
        const t0 = performance.now();
        const c = await usersApi.catalog(opened.id, db);
        setCatalogs((cur) => ({ ...cur, [db ?? ""]: c }));
        markShown(`catalog:${db ?? ""}`, t0);
        setCatalogError(null);
        return c;
      } catch (e) {
        setCatalogError(toDbError(e));
        return null;
      } finally {
        setCatalogLoading(false);
      }
    },
    [opened, kind, markShown],
  );
  const needCatalog = (page === "privs" || page === "members") && kind !== "redis";
  useEffect(() => {
    if (opened && needCatalog && !catalogs[catKey] && !catalogLoading && !catalogError) void loadCatalog(catalogDb);
  }, [opened, needCatalog, catalogs, catKey, catalogDb, catalogLoading, catalogError, loadCatalog]);

  // ---- Principals --------------------------------------------------------------------------
  const shownList: Shown[] = useMemo(() => {
    // Natural order: user_2 before user_10.
    const out: Shown[] = [...(list?.principals ?? [])].sort((a, b) => NATURAL.compare(a.id, b.id)).map((p) => ({ p, draft: null }));
    const have = new Set(out.map((s) => s.p.id));
    for (const d of pending.creates) {
      // Right after a run the refreshed list can already hold the new principal while the
      // draft is still pending: one row per id (duplicate keys leave stale rows behind).
      if (have.has(keyId(d.key))) continue;
      out.unshift({
        p: { id: keyId(d.key), key: d.key, kind: d.role ? "role" : "user", attrs: d.attrs, system: false, privileges: d.privileges },
        draft: d,
      });
    }
    return out;
  }, [list, pending.creates]);
  const filtered = useMemo(() => {
    const ids = new Set(filterPrincipals(shownList.map((s) => s.p), search, showSystem).map((p) => p.id));
    return shownList.filter((s) => ids.has(s.p.id));
  }, [shownList, search, showSystem]);
  const current = shownList.find((s) => s.p.id === selected) ?? null;

  useEffect(() => {
    // Nothing picked yet, or the picked one is gone (dropped, or a new one taken back).
    if ((!selected || !current) && list && filtered.length) setSelected(filtered[0].p.id);
  }, [selected, current, list, filtered]);

  const caps = list?.caps;
  const canEdit = !!caps?.canManage && !busy && !moved;

  // Tab status and unsaved count. "改动" everywhere is the merged changes (what runs); the
  // ticks are only mentioned next to it when they differ.
  const ticks = pendingCount(pending);
  const pendingChanges = useMemo(() => toChanges(kind, pending, catalogs), [kind, pending, catalogs]);
  const count = pendingChanges.length;
  const countText = changeCountText(count, ticks);
  useEffect(() => {
    waiting.current = count;
  }, [count]);
  useEffect(() => {
    patchTab(tab.id, {
      unsaved: count,
      busy: loading || busy,
      status: list ? { text: tr("users.nullPrincipals", { count: list.principals.filter((p) => !p.system).length, usersWord: tr(kind === "redis" ? "users.users" : "users.usersRoles", { count: list.principals.filter((p) => !p.system).length }), changeCountText: count ? ` · ${changeCountText(count, ticks, tr("users.pendingSuffix"))}` : "" }), tone: "muted" } : null,
    });
  }, [count, ticks, loading, busy, list, patchTab, tab.id, kind]);

  const refresh = useCallback(async () => {
    setEffective({});
    setEffectiveError(null);
    setCatalogError(null);
    const l = await loadList();
    const dbs = Object.keys(catalogs);
    const fresh: Record<string, ObjectCatalog | undefined> = {};
    for (const d of dbs) {
      const c = await loadCatalog(d === "" ? null : d);
      if (c) fresh[d] = c;
    }
    return { list: l, catalogs: fresh };
  }, [loadList, loadCatalog, catalogs]);

  // The connection leads elsewhere: the page opens anew there, without the changes made for here.
  const reload = async () => {
    if (!moved) return void (await refresh());
    if (count && !(await confirmAction(dropChangesConfirm(countText)))) return;
    waiting.current = 0;
    setAttempt((n) => n + 1);
  };
  useEffect(() => registerTabActions(tab.id, { refresh: () => void reload() }));

  useEffect(() => {
    if (!flash) return;
    const t = window.setTimeout(() => setFlash(null), 3500);
    return () => window.clearTimeout(t);
  }, [flash]);

  // ---- Editing ------------------------------------------------------------------------------
  const setAttr = <K extends keyof Attrs>(s: Shown, k: K, v: Attrs[K]) => {
    if (s.draft) {
      const id = keyId(s.draft.key);
      setPending((p) => ({ ...p, creates: p.creates.map((c) => (keyId(c.key) === id ? { ...c, attrs: { ...c.attrs, [k]: v } } : c)) }));
      return;
    }
    setPending((p) => {
      const draft = { ...(p.alters[s.p.id]?.attrs ?? {}), [k]: v };
      const changed = diffAttrs(s.p.attrs, draft);
      const alters = { ...p.alters };
      if (changed) alters[s.p.id] = { key: s.p.key, attrs: changed };
      else delete alters[s.p.id];
      return { ...p, alters };
    });
  };
  const attrsOf = (s: Shown): Attrs => (s.draft ? s.draft.attrs : { ...s.p.attrs, ...(pending.alters[s.p.id]?.attrs ?? {}) });

  const setPassword = (s: Shown, pw: string | null | undefined) => {
    if (s.draft) {
      const id = keyId(s.draft.key);
      setPending((p) => ({ ...p, creates: p.creates.map((c) => (keyId(c.key) === id ? { ...c, password: pw ?? null } : c)) }));
      return;
    }
    setPending((p) => {
      const passwords = { ...p.passwords };
      if (pw === undefined) delete passwords[s.p.id];
      else passwords[s.p.id] = { key: s.p.key, password: pw };
      return { ...p, passwords };
    });
  };

  const setRename = (s: Shown, to: PrincipalKey | null) => {
    setPending((p) => {
      const renames = { ...(p.renames ?? {}) };
      if (to === null || keyId(to) === s.p.id) delete renames[s.p.id];
      else renames[s.p.id] = { key: s.p.key, to };
      return { ...p, renames };
    });
  };

  const newPrincipal = async (role: boolean) => {
    if (!list) return;
    const taken = new Set(shownList.map((s) => s.p.id));
    const r = await askNewPrincipal({ kind, role, databases: list.databases, defaultDb: kind === "mongodb" ? (opened?.database ?? "admin") : null, taken });
    if (!r) return;
    const attrs: Attrs =
      kind === "postgres"
        ? { login: !role, inherit: true }
        : kind === "redis"
          ? { enabled: true, commands: ["+@read", "+@connection"], keys: [], channels: [] }
          : kind === "mysql" && !role
            ? { plugin: "caching_sha2_password" }
            : {};
    const draft: CreateDraft = { key: r.key, role: r.role, attrs, password: null, roles: [], privileges: [] };
    setPending((p) => ({ ...p, creates: [...p.creates, draft] }));
    setSelected(keyId(r.key));
    setPage("basic");
  };

  const dropPrincipal = async (s: Shown) => {
    if (!opened || !list) return;
    if (s.draft) {
      const id = keyId(s.draft.key);
      setPending((p) => {
        const cells = { ...p.cells };
        delete cells[id];
        return { ...p, creates: p.creates.filter((c) => keyId(c.key) !== id), cells };
      });
      setSelected(null);
      return;
    }
    if (pending.drops[s.p.id]) {
      setPending((p) => {
        const drops = { ...p.drops };
        delete drops[s.p.id];
        return { ...p, drops };
      });
      return;
    }
    setBusy(true);
    let check;
    try {
      check = await usersApi.dropCheck(opened.id, s.p.key, s.p.kind === "role");
    } catch (e) {
      setBusy(false);
      await showResult({ title: tr("users.couldntCheckWhatDeletingAffects"), message: toDbError(e).message, ok: false, steps: [] });
      return;
    }
    setBusy(false);
    const heirs = list.principals.filter((p) => p.id !== s.p.id && !p.system).map((p) => p.id);
    const choice = await showDrop({ kind, target: s.p.key, word: principalWord(kind, s.p), check, heirs, currentUser: caps?.currentUser ?? null });
    if (!choice) return;
    setPending((p) => ({ ...p, drops: { ...p.drops, [s.p.id]: { key: s.p.key, role: s.p.kind === "role", ...choice } } }));
  };

  const toggleColumns = async (o: DbObject) => {
    if (!opened) return;
    const k = objKey(o);
    if (expanded[k]) {
      setExpanded((cur) => ({ ...cur, [k]: undefined }));
      return;
    }
    setLoadingColumns((cur) => new Set(cur).add(k));
    try {
      const cols = await usersApi.columns(opened.id, o.database ?? catalogDb ?? "", o.schema ?? null, o.name ?? "");
      setExpanded((cur) => ({ ...cur, [k]: cols }));
    } catch (e) {
      setCatalogError(toDbError(e));
    } finally {
      setLoadingColumns((cur) => {
        const next = new Set(cur);
        next.delete(k);
        return next;
      });
    }
  };

  // ---- Run ----------------------------------------------------------------------------------
  const changes = (): Change[] => toChanges(kind, pending, catalogs);
  const confirmName = opened?.database ?? cfg?.name ?? "";
  const run = async (previewOnly: boolean) => {
    if (!opened || !list) return;
    const ch = changes();
    if (!ch.length) return;
    setBusy(true);
    let plan;
    try {
      plan = await usersApi.plan(opened.id, ch);
    } catch (e) {
      setBusy(false);
      await showResult({ title: tr("users.couldntGenerateStatements"), message: toDbError(e).message, ok: false, steps: [] });
      return;
    }
    setBusy(false);
    const ok = await showPlan({
      plan,
      connName: cfg?.name ?? "",
      prod,
      typeToConfirm: prod ? confirmName : null,
      typeLabel: opened.database ? tr("users.typeDatabaseName") : tr("users.typeConnectionName"),
      previewOnly,
      summary: ch.map(summarizeChange),
      edits: ticks,
    });
    if (!ok || previewOnly) return;
    setBusy(true);
    let outcome;
    try {
      outcome = await usersApi.apply(opened.id, ch);
    } catch (e) {
      setBusy(false);
      await showResult({ title: tr("users.runFailed"), message: toDbError(e).message, ok: false, steps: [] });
      return;
    }
    const fresh = await refresh();
    setBusy(false);
    // A renamed principal stays selected under its new name (it would otherwise fall back to the first row).
    const renamed = selected ? pending.renames?.[selected] : undefined;
    if (renamed && fresh.list?.principals.some((p) => p.id === keyId(renamed.to))) setSelected(keyId(renamed.to));
    if (outcome.ok) {
      setPending(EMPTY_PENDING);
      setFlash(tr("users.ranStatementsMs", { stepsCount: outcome.steps.length, elapsedMs: outcome.elapsedMs.toFixed(0) }));
      const nodes = new Set(outcome.steps.map((s) => s.node).filter(Boolean));
      if (nodes.size > 1) {
        await showResult({ title: tr("users.ranEveryNode"), message: tr("users.aclsPerNodeChangeRan", { size: nodes.size }), ok: true, steps: byNode(outcome.steps) });
      }
      if (outcome.aclFile) await aclSave();
    } else {
      const done = outcome.steps.filter((s) => s.status === "done");
      const pwDone = new Set(
        Object.keys(pending.passwords).filter((id) => done.some((s) => s.text.includes("***") && s.text.includes(pending.passwords[id].key.name))),
      );
      setPending((p) => rebase(p, fresh.list ?? list, { ...catalogs, ...fresh.catalogs }, pwDone));
      const rolled = outcome.steps.some((s) => s.status === "rolledBack");
      await showResult({
        title: tr("users.notEverythingRan"),
        message: rolled
          ? tr("users.failedGroupStatementsWasRolled")
          : done.length
            ? tr("users.firstTookEffectTheseCommands", { doneCount: done.length })
            : tr("users.firstOneFailedNothingWas"),
        ok: false,
        steps: byNode(outcome.steps),
      });
    }
  };

  const aclSave = async () => {
    if (!opened) return;
    const go = await confirmAction({
      title: tr("users.runACLSAVE"),
      message:
        tr("users.serverHasAclfileConfiguredACL", { nodesNote: (list?.redis?.mode === "cluster" || list?.redis?.mode === "sentinel"
          ? tr("users.runsOnceEachNodeNodes", { nodes: list.redis.nodes.join(tr("common.listSep")) })
          : "") }),
      confirmLabel: tr("users.runAcl"),
      tone: prod ? "prod" : "default",
    });
    if (!go) return;
    try {
      const steps = await usersApi.aclSave(opened.id);
      const ok = steps.every((s) => s.status === "done");
      await showResult({ title: ok ? tr("users.savedACLFile") : tr("users.aclSAVEDidntFullySucceed"), message: tr("users.resultEachNode"), ok, steps });
    } catch (e) {
      await showResult({ title: tr("users.aclSAVEFailed"), message: toDbError(e).message, ok: false, steps: [] });
    }
  };

  const discard = async () => {
    if (!count) return;
    const ok = await confirmAction({ title: tr("users.discardAllChanges"), message: tr("users.haventRunLostIncludingAny", { countText }), confirmLabel: tr("tabs.discard"), tone: "danger" });
    if (ok) setPending(EMPTY_PENDING);
  };

  // ---- Effective ----------------------------------------------------------------------------
  const effKey = current ? `${current.p.id}|${kind === "postgres" ? (catalogDb ?? "") : ""}` : "";
  const eff = effective[effKey];
  useEffect(() => {
    if (page !== "effective" || !opened || !current || current.draft || eff) return;
    if (effectiveLoading === effKey || effectiveError?.key === effKey) return;
    const key = effKey;
    setEffectiveLoading(key);
    usersApi
      .effective(opened.id, current.p.id, kind === "postgres" ? catalogDb : null)
      .then((e) => setEffective((cur) => ({ ...cur, [key]: e })))
      .catch((e) => setEffectiveError({ key, error: toDbError(e) }))
      .finally(() => setEffectiveLoading((k) => (k === key ? null : k)));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [page, opened, current?.p.id, eff, effKey, effectiveLoading, effectiveError]);

  // ---- Render -------------------------------------------------------------------------------
  const frame = cn("relative flex h-full min-h-0 flex-col bg-background", !active && "hidden");
  if (openError)
    return (
      <div className={frame}>
        <ErrorBox error={openError} onRetry={() => setAttempt((n) => n + 1)} />
      </div>
    );
  if (!opened || (!list && !listError))
    return (
      <div className={cn(frame, "items-center justify-center gap-2 text-[12.5px] text-muted-foreground")}>
        <Loader2 className="size-4 animate-spin" />
        {tr("users.readingUsersPrivileges")}</div>
    );
  if (!list)
    return (
      <div className={frame}>
        <ErrorBox error={listError!} onRetry={() => void loadList()} />
      </div>
    );

  const pageTabs: { id: Page; label: string; show: boolean }[] = [
    { id: "basic", label: tr("users.general"), show: true },
    { id: "members", label: kind === "postgres" ? tr("users.rolesMembers") : tr("users.roles"), show: hasRoles(kind) && caps!.roles },
    { id: "privs", label: kind === "redis" ? tr("users.commandsKeys") : tr("users.privileges"), show: true },
    { id: "effective", label: tr("users.effectivePrivileges"), show: true },
  ];
  const pageNow = pageTabs.find((p) => p.id === page && p.show) ? page : "basic";

  return (
    <div className={frame}>
      {active && <UsersDialogs />}
      {/* Toolbar */}
      <Toolbar className="gap-1.5 px-3">
        <ShieldCheck className="size-4 shrink-0 text-muted-foreground" />
        <TbHide step={2} className="shrink-0 text-[13px] font-medium">
          {tr("users.usersPrivileges")}</TbHide>
        {/* Connection name and account first (always whole); the version goes first when room runs out. */}
        <span
          className="flex min-w-0 items-center text-[12px] text-muted-foreground"
          title={`${cfg?.name ?? ""}${opened.serverVersion ? ` · ${opened.serverVersion}` : ""}${caps?.currentUser ? tr("users.currentAccount", { currentUser: caps.currentUser }) : ""}`}
        >
          <span className="min-w-0 truncate" data-tb-keep="all">{cfg?.name}</span>
          {opened.serverVersion && <TbHide className="shrink-0 whitespace-pre">{` · ${opened.serverVersion}`}</TbHide>}
          {caps?.currentUser && (
            <span className="shrink-0 whitespace-pre" data-tb-keep="all">
              <TbAlt full={tr("users.currentAccount", { currentUser: caps.currentUser })} short={` · ${caps.currentUser}`} />
            </span>
          )}
        </span>
        {list.redis && list.redis.mode !== "single" && (
          <span className="shrink-0 rounded-full bg-muted px-2 py-px text-[11px] whitespace-nowrap text-muted-foreground" title={list.redis.nodes.join("\n")}>
            {list.redis.mode === "cluster" ? (
              <TbAlt full={tr("users.clusterChangesGoNodes", { nodesCount: list.redis.nodes.length })} short={tr("users.clusterNodes", { nodesCount: list.redis.nodes.length })} />
            ) : (
              <TbAlt full={tr("users.sentinelChangesGoPrimaryReplicas", { replicasCount: list.redis.nodes.length - 1 })} short={tr("users.sentinelNodes", { nodesCount: list.redis.nodes.length })} />
            )}
          </span>
        )}
        <div className="ml-auto flex shrink-0 items-center gap-1.5">
          {flash && <span className="text-[12px] whitespace-nowrap text-success">{flash}</span>}
          <Button size="sm" variant="ghost" onClick={() => void reload()} disabled={loading || busy} title={tr("users.refreshR")}>
            <RefreshCw className={cn(loading && "animate-spin")} />
            <TbText>{tr("sidebar.refresh")}</TbText>
          </Button>
          <Button
            size="sm"
            variant="secondary"
            onClick={() => void newPrincipal(false)}
            disabled={!canEdit}
            title={kind === "redis" ? tr("users.newACLUser") : tr("users.newUser")}
          >
            <UserPlus />
            <TbText>{kind === "redis" ? tr("users.newACLUser") : tr("users.newUser")}</TbText>
          </Button>
          {hasRoles(kind) && caps!.roles && (
            <Button size="sm" variant="secondary" onClick={() => void newPrincipal(true)} disabled={!canEdit} title={tr("users.newRole")}>
              <Users />
              <TbText>{tr("users.newRole")}</TbText>
            </Button>
          )}
          <span className="mx-1 h-4 w-px bg-border" />
          <Button size="sm" variant="ghost" disabled={!count || busy} onClick={() => void discard()} title={tr("users.discardAll")}>
            <Undo2 />
            <TbText>{tr("tabs.discard")}</TbText>
          </Button>
          <Button size="sm" variant="secondary" disabled={!count || busy} onClick={() => void run(true)} title={tr("users.previewStatementsRun")}>
            <FileCode2 />
            <TbText>{tr("palette.previewSQL")}</TbText>
          </Button>
          <Button
            size="sm"
            variant={prod ? "destructive" : "default"}
            disabled={!count || busy || moved}
            onClick={() => void run(false)}
            title={count ? tr("users.run", { countText }) : tr("common.run")}
          >
            {busy ? <Loader2 className="animate-spin" /> : <Play />}
            <TbText step={3}>{tr("common.run")}</TbText>
            {count ? <span className="group-data-[tb3]/tb:hidden">{tr("users.countInParens", { count })}</span> : null}
            {count ? <span className="hidden tabular-nums group-data-[tb3]/tb:inline">{count}</span> : null}
          </Button>
        </div>
      </Toolbar>
      {moved && (
        <Banner tone="warning">
          {tr("users.connectionChangedRefresh")}
          <Button size="sm" variant="secondary" className="ml-2" onClick={() => void reload()} disabled={busy}>
            {tr("common.refresh")}</Button>
        </Banner>
      )}
      {droppedText && !moved && (
        <Banner tone="warning" onClose={() => setDroppedText(null)}>
          {droppedText}</Banner>
      )}
      {!caps!.canManage && (
        <Banner tone="warning">
          <span className="font-medium">{tr("users.currentAccountCantChangeUsers", { currentUser: caps!.currentUser ? ` ${caps!.currentUser} ` : "" })}</span>
          {caps!.missing && <span className="ml-1 opacity-90">{tr("users.needs", { missing: caps!.missing })}</span>}
        </Banner>
      )}
      {/* The "manage" notice says the same as the banner above. */}
      <Notices notices={caps!.canManage ? list.notices : list.notices.filter((n) => n.scope !== "manage")} />
      {list.redis?.note && <Banner tone="muted">{list.redis.note}</Banner>}
      <div className="flex min-h-0 flex-1">
        {/* List */}
        <div className="flex w-[clamp(180px,30%,260px)] shrink-0 flex-col border-r border-border">
          <div className="space-y-1 border-b border-border p-2">
            <div className="relative">
              <Search className="pointer-events-none absolute top-1.5 left-2 size-3.5 text-faint-foreground" />
              <Input value={search} onChange={(e) => setSearch(e.target.value)} placeholder={tr("users.search", { count: list.principals.filter((p) => showSystem || !p.system).length, usersWord: tr(kind === "redis" ? "users.users" : "users.usersAndRoles", { count: list.principals.filter((p) => showSystem || !p.system).length }) })} className="h-6 pl-7 text-xs" />
            </div>
            {list.principals.some((p) => p.system) && (
              <label className="flex items-center gap-1.5 text-[11.5px] whitespace-nowrap text-muted-foreground">
                <input type="checkbox" checked={showSystem} onChange={(e) => setShowSystem(e.target.checked)} />
                <span className="truncate">{tr("users.showSystem", { rolesWord: kind === "postgres" ? tr("users.rolesPg") : tr("users.accounts") })}</span>
              </label>
            )}
          </div>
          <PrincipalList kind={kind} items={filtered} selected={current?.p.id ?? null} pending={pending} changes={pendingChanges} onSelect={setSelected} currentUser={caps?.currentUser ?? null} />
          <div className="truncate border-t border-border px-2 py-1 text-[11px] text-faint-foreground" title={tr("users.serverReadTimeTimeRequest")}>
            {tr("users.readMs", { tookMs: list.tookMs.toFixed(0), list: shownMs.list !== undefined && tr("users.shownMs", { list: shownMs.list.toFixed(0) }) })}
          </div>
        </div>
        {/* Detail */}
        <div className="flex min-w-0 flex-1 flex-col">
          {!current ? (
            <div className="flex flex-1 items-center justify-center text-[12.5px] text-muted-foreground">{tr("users.select", { userWord: kind === "redis" ? tr("users.user") : tr("users.userRole") })}</div>
          ) : (
            <>
              {/* Name, page tabs, delete: on one line when there is room, else the tabs move below the name. */}
              <div className="flex shrink-0 flex-wrap items-center gap-x-2 border-b border-border px-3 pt-2 whitespace-nowrap">
                <div className="mr-3 flex max-w-full min-w-0 items-center gap-1.5 pb-1.5">
                  {current.p.kind === "role" ? <Users className="size-4 shrink-0 text-muted-foreground" /> : <CircleUser className="size-4 shrink-0 text-muted-foreground" />}
                  <span className="truncate font-mono text-[13px] font-medium" title={current.p.id}>
                    {current.p.id}
                  </span>
                  {current.draft && <span className="shrink-0 rounded bg-primary/15 px-1.5 text-[10.5px] text-primary">{tr("users.newNotRun")}</span>}
                  {pending.drops[current.p.id] && <span className="shrink-0 rounded bg-destructive/15 px-1.5 text-[10.5px] text-destructive">{tr("users.deleted")}</span>}
                </div>
                <div className="flex flex-1 items-center gap-2">
                  <div role="tablist" className="flex shrink-0 gap-0.5">
                    {pageTabs
                      .filter((p) => p.show)
                      .map((p) => (
                        <button
                          key={p.id}
                          role="tab"
                          aria-selected={pageNow === p.id}
                          className={cn("border-b-2 px-2.5 pb-1.5 text-[12.5px]", pageNow === p.id ? "border-primary text-foreground" : "border-transparent text-muted-foreground hover:text-foreground")}
                          onClick={() => setPage(p.id)}
                        >
                          {p.label}
                        </button>
                      ))}
                  </div>
                  <div className="ml-auto pb-1.5">
                    <Button
                      size="sm"
                      variant="ghost"
                      className="text-destructive"
                      disabled={!canEdit || current.p.system || (current.p.id === caps?.currentUser && !current.draft)}
                      onClick={() => void dropPrincipal(current)}
                      title={current.p.id === caps?.currentUser ? tr("users.cantDeleteAccountCurrentConnection") : undefined}
                    >
                      {pending.drops[current.p.id] ? <Undo2 /> : <Trash2 />}
                      {pending.drops[current.p.id] ? tr("users.undoDelete") : current.draft ? tr("users.remove") : tr("sidebar.delete")}
                    </Button>
                  </div>
                </div>
              </div>
              {pageNow === "basic" && (
                <BasicPage kind={kind} s={current} attrs={attrsOf(current)} canEdit={canEdit && !current.p.system} pending={pending} onAttr={(k, v) => setAttr(current, k, v)} onPassword={(pw) => setPassword(current, pw)}
                  rename={{ currentUser: caps?.currentUser ?? null, taken: new Set(list.principals.map((x) => x.id)), onRename: (to) => setRename(current, to) }}
                />
              )}
              {pageNow === "members" && (
                <MembersPage kind={kind} s={current} list={list} pending={pending} catalog={catalog ?? null} canEdit={canEdit} onPending={setPending} />
              )}
              {pageNow === "privs" &&
                (kind === "redis" ? (
                  <RedisRules s={current} attrs={attrsOf(current)} canEdit={canEdit} onAttr={(k, v) => setAttr(current, k, v)} openedId={opened.id} />
                ) : (
                  <PrivsPage
                    kind={kind}
                    s={current}
                    list={list}
                    catalog={catalog ?? null}
                    catalogDb={catalogDb}
                    onCatalogDb={(d) => {
                      setCatalogError(null);
                      setCatalogDb(d);
                    }}
                    loading={catalogLoading}
                    shownMs={shownMs[`catalog:${catKey}`]}
                    error={catalogError}
                    onRetry={() => {
                      setCatalogError(null);
                      void loadCatalog(catalogDb);
                    }}
                    pending={pending}
                    onPending={setPending}
                    canEdit={canEdit}
                    expanded={expanded}
                    loadingColumns={loadingColumns}
                    onToggleColumns={(o) => void toggleColumns(o)}
                    currentUser={caps?.currentUser ?? null}
                  />
                ))}
              {pageNow === "effective" && (
                <EffectivePage
                  kind={kind}
                  s={current}
                  eff={eff ?? null}
                  loading={effectiveLoading === effKey}
                  error={effectiveError?.key === effKey ? effectiveError.error : null}
                  databases={list.databases}
                  db={catalogDb}
                  onDb={(d) => setCatalogDb(d)}
                  onRetry={() => {
                    setEffectiveError(null);
                    setEffective((cur) => ({ ...cur, [effKey]: undefined }));
                  }}
                />
              )}
            </>
          )}
        </div>
      </div>
      {count > 0 && <PendingBar changes={pendingChanges} ticks={ticks} />}
    </div>
  );
}

// ---- List -----------------------------------------------------------------------------------

function PrincipalList({
  kind,
  items,
  selected,
  pending,
  changes,
  onSelect,
  currentUser,
}: {
  kind: DbKind;
  items: Shown[];
  selected: string | null;
  pending: Pending;
  /** Merged changes: the badge counts what will run for each principal. */
  changes: Change[];
  onSelect: (id: string) => void;
  currentUser: string | null;
}) {
  const perPrincipal = useMemo(() => {
    const m = new Map<string, number>();
    for (const c of changes) m.set(keyId(c.key), (m.get(keyId(c.key)) ?? 0) + 1);
    return m;
  }, [changes]);
  // Windowed: hundreds of accounts.
  const ROW = 26;
  const ref = useRef<HTMLDivElement>(null);
  const [top, setTop] = useState(0);
  const [h, setH] = useState(500);
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setH(el.clientHeight));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  const first = Math.max(0, Math.floor(top / ROW) - 5);
  const last = Math.min(items.length, Math.ceil((top + h) / ROW) + 5);
  return (
    <div ref={ref} className="relative min-h-0 flex-1 overflow-auto" onScroll={(e) => setTop(e.currentTarget.scrollTop)} role="listbox" aria-label={tr("users.usersAndRolesTitle")}>
      <div style={{ height: items.length * ROW, position: "relative" }}>
        {items.slice(first, last).map((s, i) => {
          const p = s.p;
          const n = perPrincipal.get(p.id) ?? 0;
          const off = p.attrs.locked || p.attrs.enabled === false || (kind === "postgres" && p.kind === "user" && p.attrs.login === false);
          return (
            <button
              key={p.id}
              role="option"
              aria-selected={selected === p.id}
              className={cn("absolute left-0 flex w-full items-center gap-1.5 px-2 text-left text-[12.5px]", selected === p.id ? "bg-selection" : "hover:bg-hover")}
              style={{ top: (first + i) * ROW, height: ROW }}
              onClick={() => onSelect(p.id)}
            >
              {p.kind === "role" ? <Users className="size-3.5 shrink-0 text-muted-foreground" /> : <CircleUser className="size-3.5 shrink-0 text-muted-foreground" />}
              <span className={cn("truncate font-mono", (p.system || off) && "text-muted-foreground", pending.drops[p.id] && "line-through")}>{p.id}</span>
              {p.attrs.superuser && <span className="shrink-0 rounded-[3px] bg-warning/15 px-1 text-[10px] text-warning">{tr("users.superuser")}</span>}
              {p.attrs.locked && <Lock className="size-3 shrink-0 text-muted-foreground" />}
              {p.id === currentUser && <span className="shrink-0 text-[10px] text-primary">{tr("explain.current")}</span>}
              {s.draft && <span className="shrink-0 rounded-[3px] bg-primary/15 px-1 text-[10px] text-primary">{tr("users.new")}</span>}
              {n > 0 && <span className="ml-auto shrink-0 rounded-full bg-primary px-1.5 text-[10px] text-primary-foreground">{n}</span>}
            </button>
          );
        })}
      </div>
      {items.length === 0 && <div className="p-3 text-center text-[12px] text-muted-foreground">{tr("users.noMatches")}</div>}
    </div>
  );
}

// ---- Basic ----------------------------------------------------------------------------------

function Row({ label, children, hint }: { label: string; children: ReactNode; hint?: string }) {
  return (
    // The field moves below its label when the page is narrower than label + 15rem.
    <div className="flex flex-wrap items-start gap-x-3 gap-y-0.5 py-1">
      <div className="w-32 shrink-0 pt-1 text-[12px] text-muted-foreground">{label}</div>
      <div className="min-w-[15rem] flex-1">
        {children}
        {hint && <div className="mt-0.5 text-[11px] text-faint-foreground">{hint}</div>}
      </div>
    </div>
  );
}

function Toggle({ label, value, onChange, disabled, hint, danger }: { label: string; value: boolean | undefined; onChange: (v: boolean) => void; disabled: boolean; hint?: string; danger?: boolean }) {
  return (
    <label className={cn("flex items-center gap-1.5 text-[12.5px] whitespace-nowrap", disabled && "opacity-60")} title={hint}>
      <input type="checkbox" checked={!!value} disabled={disabled} onChange={(e) => onChange(e.target.checked)} />
      <span className={cn("font-mono", danger && value && "text-warning")}>{label}</span>
    </label>
  );
}

function NumberField({ value, onChange, disabled, placeholder }: { value: number | undefined; onChange: (v: number | undefined) => void; disabled: boolean; placeholder?: string }) {
  const [text, setText] = useState(value === undefined ? "" : String(value));
  useEffect(() => setText(value === undefined ? "" : String(value)), [value]);
  return (
    <Input
      className="h-6 w-32 text-xs"
      value={text}
      disabled={disabled}
      placeholder={placeholder}
      onChange={(e) => {
        setText(e.target.value);
        const t = e.target.value.trim();
        if (t === "") onChange(undefined);
        else if (/^-?\d+$/.test(t)) onChange(Number(t));
      }}
    />
  );
}

function BasicPage({
  kind,
  s,
  attrs,
  canEdit,
  pending,
  onAttr,
  onPassword,
  rename,
}: {
  kind: DbKind;
  s: Shown;
  attrs: Attrs;
  canEdit: boolean;
  pending: Pending;
  onAttr: <K extends keyof Attrs>(k: K, v: Attrs[K]) => void;
  onPassword: (pw: string | null | undefined) => void;
  rename: RenameProps;
}) {
  const p = s.p;
  return (
    <div className="min-h-0 flex-1 overflow-auto px-4 py-3">
      <div className="max-w-[760px]">
        <Row label={tr("common.type")}>
          <span className="text-[12.5px]">
            {principalWord(kind, p)}
            {p.system && <span className="ml-2 text-muted-foreground">{tr("users.builtCantChanged")}</span>}
          </span>
        </Row>
        {!s.draft && <RenameRow kind={kind} s={s} pending={pending} canEdit={canEdit} {...rename} />}
        {p.comment && (
          <Row label={tr("users.description")}>
            <span className="text-[12.5px]">{p.comment}</span>
          </Row>
        )}
        {kind === "postgres" && (
          <>
            <Row label={tr("users.attributes")} hint={tr("users.changesAddedPendingListTake")}>
              <div className="grid grid-cols-[repeat(auto-fill,minmax(8.5rem,1fr))] gap-x-4 gap-y-1">
                <Toggle label="LOGIN" value={attrs.login} onChange={(v) => onAttr("login", v)} disabled={!canEdit} hint={tr("users.logUser")} />
                <Toggle label="SUPERUSER" value={attrs.superuser} onChange={(v) => onAttr("superuser", v)} disabled={!canEdit} danger />
                <Toggle label="CREATEDB" value={attrs.createdb} onChange={(v) => onAttr("createdb", v)} disabled={!canEdit} />
                <Toggle label="CREATEROLE" value={attrs.createrole} onChange={(v) => onAttr("createrole", v)} disabled={!canEdit} />
                <Toggle label="REPLICATION" value={attrs.replication} onChange={(v) => onAttr("replication", v)} disabled={!canEdit} danger />
                <Toggle label="BYPASSRLS" value={attrs.bypassrls} onChange={(v) => onAttr("bypassrls", v)} disabled={!canEdit} danger />
                <Toggle label="INHERIT" value={attrs.inherit} onChange={(v) => onAttr("inherit", v)} disabled={!canEdit} hint={tr("users.inheritsPrivilegesRoles")} />
              </div>
            </Row>
            <Row label={tr("users.connectionLimit")} hint={tr("users.n1MeansNoLimit")}>
              <NumberField value={attrs.connLimit} onChange={(v) => onAttr("connLimit", v ?? -1)} disabled={!canEdit} placeholder="-1" />
            </Row>
            <Row label={tr("users.validUntil")} hint={tr("users.example20270101Leave")}>
              <Input className="h-6 w-56 text-xs" value={attrs.validUntil ?? ""} disabled={!canEdit} placeholder="infinity" onChange={(e) => onAttr("validUntil", e.target.value)} />
            </Row>
          </>
        )}
        {kind === "mysql" && (
          <>
            {p.kind === "user" && (
              <Row label={tr("users.authPlugin")} hint={s.draft ? undefined : tr("users.changingPluginNeedsNewPassword")}>
                <select className="h-6 rounded-md border border-input-border bg-input px-1.5 text-xs" disabled={!canEdit} value={attrs.plugin ?? ""} onChange={(e) => onAttr("plugin", e.target.value)}>
                  {[...new Set([...(attrs.plugin ? [attrs.plugin] : []), ...MYSQL_PLUGINS])].map((x) => (
                    <option key={x}>{x}</option>
                  ))}
                </select>
              </Row>
            )}
            <Row label={tr("users.accountStatus")}>
              <div className="flex flex-wrap gap-x-4 gap-y-1">
                <Toggle label={tr("users.lockedACCOUNTLOCK")} value={attrs.locked} onChange={(v) => onAttr("locked", v)} disabled={!canEdit} />
                {p.kind === "user" && <Toggle label={tr("users.passwordExpiredMustChangeNext")} value={attrs.passwordExpired} onChange={(v) => onAttr("passwordExpired", v)} disabled={!canEdit} />}
              </div>
            </Row>
            {p.kind === "user" && (
              <Row label={tr("users.passwordLifetimeDays")} hint={tr("users.emptyServerDefault0Never")}>
                <NumberField
                  value={attrs.passwordLifetime !== undefined && attrs.passwordLifetime < 0 ? undefined : attrs.passwordLifetime}
                  onChange={(v) => onAttr("passwordLifetime", v === undefined || v < 0 ? -1 : v)}
                  disabled={!canEdit}
                  placeholder={tr("grid.default")}
                />
              </Row>
            )}
            <Row label={tr("users.resourceLimits")} hint={tr("users.n0NoLimit")}>
              <div className="grid grid-cols-[repeat(auto-fill,minmax(15rem,1fr))] gap-x-4 gap-y-1 text-[12px] whitespace-nowrap">
                <label className="flex items-center gap-2">
                  <span className="w-28 text-muted-foreground">{tr("users.queriesPerHour")}</span>
                  <NumberField value={attrs.maxQueries} onChange={(v) => onAttr("maxQueries", v ?? 0)} disabled={!canEdit} placeholder="0" />
                </label>
                <label className="flex items-center gap-2">
                  <span className="w-28 text-muted-foreground">{tr("users.updatesPerHour")}</span>
                  <NumberField value={attrs.maxUpdates} onChange={(v) => onAttr("maxUpdates", v ?? 0)} disabled={!canEdit} placeholder="0" />
                </label>
                <label className="flex items-center gap-2">
                  <span className="w-28 text-muted-foreground">{tr("users.connectionsPerHour")}</span>
                  <NumberField value={attrs.maxConnections} onChange={(v) => onAttr("maxConnections", v ?? 0)} disabled={!canEdit} placeholder="0" />
                </label>
                <label className="flex items-center gap-2">
                  <span className="w-28 text-muted-foreground">{tr("users.concurrentConnections")}</span>
                  <NumberField value={attrs.maxUserConnections} onChange={(v) => onAttr("maxUserConnections", v ?? 0)} disabled={!canEdit} placeholder="0" />
                </label>
              </div>
            </Row>
            {attrs.passwordChanged && (
              <Row label={tr("users.passwordLastChanged")}>
                <span className="text-[12.5px]">{attrs.passwordChanged}</span>
              </Row>
            )}
          </>
        )}
        {kind === "mongodb" && (
          <>
            <Row label={tr("users.database")}>
              <span className="font-mono text-[12.5px]">{p.key.db}</span>
            </Row>
            {p.kind === "user" && (
              <Row label={tr("users.authMechanism")} hint={s.draft ? undefined : tr("users.onlyChosenWhenCreating")}>
                <div className="flex flex-wrap gap-x-3 gap-y-1">
                  {MONGO_MECHANISMS.map((m) => (
                    <Toggle
                      key={m}
                      label={m}
                      value={(attrs.mechanisms ?? []).includes(m)}
                      disabled={!canEdit || !s.draft}
                      onChange={(v) => onAttr("mechanisms", v ? [...(attrs.mechanisms ?? []), m] : (attrs.mechanisms ?? []).filter((x) => x !== m))}
                    />
                  ))}
                </div>
              </Row>
            )}
            {p.kind === "user" && (
              <Row label="customData" hint={tr("users.jsonObjectEmpty")}>
                <textarea
                  className="h-20 w-full rounded-md border border-input-border bg-input p-1.5 font-mono text-[11.5px]"
                  spellCheck={false}
                  disabled={!canEdit}
                  value={attrs.customData ?? ""}
                  onChange={(e) => onAttr("customData", e.target.value)}
                />
              </Row>
            )}
          </>
        )}
        {kind === "redis" && (
          <>
            <Row label={tr("users.status")}>
              <div className="flex flex-wrap gap-x-4 gap-y-1">
                <Toggle label={tr("users.enabled")} value={attrs.enabled} onChange={(v) => onAttr("enabled", v)} disabled={!canEdit} />
                <Toggle label={tr("users.noPasswordNopass")} value={attrs.nopass} onChange={(v) => onAttr("nopass", v)} disabled={!canEdit} danger />
              </div>
            </Row>
            {!s.draft && (
              <Row label={tr("conn.password")}>
                <span className="text-[12.5px] text-muted-foreground">{attrs.nopass ? tr("users.noPasswordNeeded") : tr("users.passwordsSetOnlyHashesStored", { passwords: p.attrs.passwords ?? 0 })}</span>
              </Row>
            )}
          </>
        )}
        {(p.kind === "user" || kind === "postgres") && !p.system && (kind !== "redis" || !attrs.nopass) && (
          <PasswordRow kind={kind} s={s} pending={pending} canEdit={canEdit} onPassword={onPassword} />
        )}
      </div>
    </div>
  );
}

interface RenameProps {
  /** The account the page is logged in as. */
  currentUser: string | null;
  /** Ids already taken. */
  taken: Set<string>;
  onRename: (to: PrincipalKey | null) => void;
}

function RenameRow({ kind, s, pending, canEdit, currentUser, taken, onRename }: { kind: DbKind; s: Shown; pending: Pending; canEdit: boolean } & RenameProps) {
  const p = s.p;
  const queued = pending.renames?.[p.id];
  const [editing, setEditing] = useState(false);
  const [name, setName] = useState(p.key.name);
  const [host, setHost] = useState(p.key.host ?? "%");
  useEffect(() => {
    setEditing(false);
    setName(p.key.name);
    setHost(p.key.host ?? "%");
  }, [p.id, p.key.name, p.key.host]);
  const blocked = renameBlocked(kind, p, currentUser, !!pending.drops[p.id]);
  const mysql = kind === "mysql";
  const to: PrincipalKey = mysql ? { name: name.trim(), host: host.trim() || "%" } : { name: name.trim() };
  const toId = keyId(to);
  const problem = !to.name ? tr("users.newNameCantEmpty") : toId === p.id ? null : taken.has(toId) ? tr("users.alreadyExists", { toId }) : null;
  const hint =
    kind === "postgres"
      ? tr("users.alterROLERENAMEPrivilegesMemberships")
      : tr("users.renameUSERChangeBothUser");
  const add = async () => {
    if (problem || toId === p.id) return;
    if (mysql && p.id === currentUser) {
      const ok = await confirmAction({
        title: tr("users.renameAccountYoureLogged"),
        message: tr("users.pageConnectedAfterRenamingConnection", { id: p.id, toId }),
        confirmLabel: tr("users.addPending"),
        tone: "danger",
      });
      if (!ok) return;
    }
    onRename(to);
    setEditing(false);
  };
  return (
    <Row label={tr("library.name")} hint={blocked ?? (editing || queued ? hint : undefined)}>
      {queued ? (
        <div className="flex flex-wrap items-center gap-1.5 text-[12.5px]">
          <span className="font-mono">{p.id}</span>
          <span className="text-muted-foreground">→</span>
          <span className="rounded-[3px] bg-primary/15 px-1 font-mono text-primary">{keyId(queued.to)}</span>
          <span className="text-muted-foreground">{tr("users.pendingInline")}</span>
          <Button size="sm" variant="ghost" onClick={() => onRename(null)}>
            <Undo2 />
            {tr("users.undoRename")}</Button>
        </div>
      ) : editing ? (
        <div className="flex flex-wrap items-center gap-1.5">
          <Input className="h-6 w-48 font-mono text-xs" value={name} autoFocus aria-label={tr("users.newName")} onChange={(e) => setName(e.target.value)} onKeyDown={(e) => e.key === "Enter" && void add()} />
          {mysql && (
            <>
              <span className="text-muted-foreground">@</span>
              <Input className="h-6 w-32 font-mono text-xs" value={host} aria-label={tr("conn.host")} placeholder="%" onChange={(e) => setHost(e.target.value)} onKeyDown={(e) => e.key === "Enter" && void add()} />
            </>
          )}
          <Button size="sm" disabled={!!problem || toId === p.id} onClick={() => void add()}>
            {tr("users.addPending")}</Button>
          <Button size="sm" variant="ghost" onClick={() => setEditing(false)}>
            {tr("tabs.cancel")}</Button>
          {problem && <span className="text-[12px] text-destructive">{problem}</span>}
        </div>
      ) : (
        <div className="flex flex-wrap items-center gap-1.5 text-[12.5px]">
          <span className="font-mono">{p.id}</span>
          <Button size="sm" variant="ghost" disabled={!canEdit || !!blocked} title={blocked ?? (mysql ? tr("users.changeUserNameHost") : tr("tabs.rename"))} onClick={() => setEditing(true)}>
            <PencilLine />
            {tr("users.rename")}</Button>
          {mysql && p.id === currentUser && !blocked && <span className="text-[11.5px] text-warning">{tr("users.accountYoureLoggedCurrentConnection")}</span>}
        </div>
      )}
    </Row>
  );
}

function PasswordRow({ kind, s, pending, canEdit, onPassword }: { kind: DbKind; s: Shown; pending: Pending; canEdit: boolean; onPassword: (pw: string | null | undefined) => void }) {
  const value = s.draft ? (s.draft.password ?? "") : (pending.passwords[s.p.id]?.password ?? "");
  const removing = !s.draft && pending.passwords[s.p.id]?.password === null;
  const set = !!value || removing;
  const generate = async () => {
    const pw = generatePassword(24);
    onPassword(pw);
    await revealPassword(s.p.id, pw);
  };
  return (
    <Row
      label={s.draft ? tr("conn.password") : tr("users.newPassword")}
      hint={
        kind === "postgres"
          ? tr("users.sentServer")
          : kind === "redis"
            ? tr("users.sentServerSHA256Hash")
            : tr("users.shownSQLPreviewQueryHistory")
      }
    >
      <div className="flex flex-wrap items-center gap-1.5">
        <KeyRound className="size-3.5 text-muted-foreground" />
        <Input
          type="password"
          className="h-6 w-64 font-mono text-xs"
          value={value}
          disabled={!canEdit || removing}
          placeholder={
            removing
              ? tr("users.passwordRemoved")
              : !s.draft
                ? tr("users.leaveEmptyKeep")
                : kind === "mongodb"
                  ? tr("grid.required")
                  : kind === "redis"
                    ? tr("users.ifEmptyOnlyNopassLogin")
                    : s.p.kind === "role"
                      ? tr("users.rolesUsuallyDontNeedPassword")
                      : tr("users.recommended")
          }
          autoComplete="new-password"
          onChange={(e) => onPassword(e.target.value ? e.target.value : s.draft ? null : undefined)}
        />
        <Button size="sm" variant="secondary" disabled={!canEdit} onClick={() => void generate()}>
          {tr("users.generateRandomPassword")}</Button>
        {set && !s.draft && (
          <Button size="sm" variant="ghost" onClick={() => onPassword(undefined)}>
            <X />
            {tr("users.keep")}</Button>
        )}
        {kind === "postgres" && !s.draft && !set && (
          <Button size="sm" variant="ghost" disabled={!canEdit} onClick={() => onPassword(null)} title={tr("users.alterROLEPASSWORDNULLPassword")}>
            {tr("users.removePassword")}</Button>
        )}
      </div>
    </Row>
  );
}

// ---- Members ----------------------------------------------------------------------------------

function MembersPage({
  kind,
  s,
  list,
  pending,
  catalog,
  canEdit,
  onPending,
}: {
  kind: DbKind;
  s: Shown;
  list: UserList;
  pending: Pending;
  catalog: ObjectCatalog | null;
  canEdit: boolean;
  onPending: (fn: (p: Pending) => Pending) => void;
}) {
  const p = s.p;
  const toRole = p.kind === "role";
  const mine = list.memberships.filter((m) => m.member === p.id);
  const members = list.memberships.filter((m) => m.role === p.id);
  const [pick, setPick] = useState("");
  const [pickDb, setPickDb] = useState(p.key.db ?? "admin");
  const [admin, setAdmin] = useState(false);
  const roleKey = (id: string): PrincipalKey => {
    const found = list.principals.find((x) => x.id === id);
    if (found) return found.key;
    if (kind === "mongodb") {
      const i = id.indexOf(".");
      return { name: id.slice(i + 1), db: id.slice(0, i) };
    }
    return { name: id };
  };
  const edit = (m: { member: string; role: string; admin: boolean }, grant: boolean, isMember: boolean, isAdmin: boolean) =>
    onPending((pd) => setMember(pd, { key: roleKey(m.member), role: roleKey(m.role), grant, admin: m.admin, toRole: list.principals.find((x) => x.id === m.member)?.kind === "role" }, isMember, isAdmin));
  const pendingFor = (member: string, role: string) => pending.members[`${member}|${role}`];
  const added = Object.values(pending.members).filter((m) => m.grant && keyId(m.key) === p.id && !mine.some((x) => x.role === keyId(m.role)));
  const candidates =
    kind === "mongodb"
      ? null
      : list.principals.filter((x) => x.id !== p.id && (kind === "mysql" || x.kind === "role" || !x.attrs.login) && !mine.some((m) => m.role === x.id))
          // MySQL: any account can be granted, but real roles go first
          .sort((a, b) => Number(b.kind === "role") - Number(a.kind === "role"));
  const mongoRoles = useMemo(() => {
    if (kind !== "mongodb" || !catalog) return [];
    const cols = catalog.columns.find((c) => c.kind === (pickDb === "admin" ? "global" : "database"));
    const db = catalog.columns.find((c) => c.kind === "database")?.privileges ?? [];
    return [...new Set([...(pickDb === "admin" ? (cols?.privileges ?? []) : []), ...db])];
  }, [kind, catalog, pickDb]);
  const defaults = pending.defaultRoles[p.id]?.roles.map(keyId) ?? mine.filter((m) => m.defaultRole).map((m) => m.role);
  const setDefault = (role: string, on: boolean) => {
    const next = on ? [...defaults, role] : defaults.filter((r) => r !== role);
    const orig = mine.filter((m) => m.defaultRole).map((m) => m.role);
    onPending((pd) => {
      const defaultRoles = { ...pd.defaultRoles };
      if ([...next].sort().join() === [...orig].sort().join()) delete defaultRoles[p.id];
      else defaultRoles[p.id] = { key: p.key, roles: next.map(roleKey) };
      return { ...pd, defaultRoles };
    });
  };

  const roleRow = (m: Membership | { role: string; member: string; admin: boolean }, isNew: boolean, other: string, isMine: boolean) => {
    const pe = pendingFor(m.member, m.role);
    const revoking = pe && !pe.grant;
    return (
      <tr key={`${m.member}|${m.role}`} className={cn("border-b border-border/50", isNew && "bg-primary/8", revoking && "bg-destructive/8")}>
        <td className={cn("py-1 pr-3 font-mono", revoking && "line-through")}>{other}</td>
        {kind === "postgres" && (
          <>
            <td className="pr-3 text-center">{(pe?.admin ?? m.admin) ? "✓" : ""}</td>
            <td className="pr-3 text-center">{"inherit" in m && m.inherit !== undefined ? (m.inherit ? "✓" : "") : "—"}</td>
            <td className="pr-3 text-center">{"set" in m && m.set !== undefined ? (m.set ? "✓" : "") : "—"}</td>
          </>
        )}
        {kind === "mysql" && isMine && (
          <td className="pr-3 text-center">
            <input type="checkbox" disabled={!canEdit || revoking} checked={defaults.includes(m.role)} onChange={(e) => setDefault(m.role, e.target.checked)} />
          </td>
        )}
        <td className="text-right">
          {isNew ? (
            <Button size="sm" variant="ghost" onClick={() => edit(m, false, false, false)}>
              {tr("users.undo")}</Button>
          ) : revoking ? (
            <Button size="sm" variant="ghost" onClick={() => edit(m, true, true, m.admin)}>
              {tr("users.undo")}</Button>
          ) : (
            <Button size="sm" variant="ghost" className="text-destructive" disabled={!canEdit} onClick={() => edit(m, false, true, m.admin)}>
              {tr("users.revoke")}</Button>
          )}
        </td>
      </tr>
    );
  };

  return (
    <div className="min-h-0 flex-1 space-y-5 overflow-auto px-4 py-3 text-[12.5px]">
      <section>
        <h3 className="mb-1.5 font-medium">{p.id} {kind === "postgres" ? tr("users.memberTheseRoles") : tr("users.hasTheseRoles")}</h3>
        <table className="w-full max-w-[720px] border-collapse">
          <thead className="text-left text-[11px] text-muted-foreground">
            <tr className="border-b border-border">
              <th className="py-1 font-normal">{tr("users.role")}</th>
              {kind === "postgres" && (
                <>
                  <th className="w-24 text-center font-normal" title={tr("users.grantRoleOthers")}>ADMIN</th>
                  <th className="w-24 text-center font-normal" title={tr("users.inheritsRolesPrivilegesSetPer")}>INHERIT</th>
                  <th className="w-24 text-center font-normal" title={tr("users.canSet")}>SET</th>
                </>
              )}
              {kind === "mysql" && <th className="w-24 text-center font-normal" title={tr("users.activatedAutomaticallyAfterLogin")}>{tr("users.default")}</th>}
              <th className="w-20" />
            </tr>
          </thead>
          <tbody>
            {mine.map((m) => roleRow(m, false, m.role, true))}
            {added.map((m) => roleRow({ role: keyId(m.role), member: keyId(m.key), admin: m.admin }, true, keyId(m.role), true))}
            {mine.length + added.length === 0 && (
              <tr>
                <td colSpan={6} className="py-2 text-muted-foreground">
                  {tr("users.none")}</td>
              </tr>
            )}
          </tbody>
        </table>
        {canEdit && (
          <div className="mt-2 flex flex-wrap items-center gap-1.5">
            {kind === "mongodb" ? (
              <>
                <select className="h-6 rounded-md border border-input-border bg-input px-1 text-xs" value={pickDb} onChange={(e) => setPickDb(e.target.value)}>
                  {[...new Set(["admin", ...list.databases])].map((d) => (
                    <option key={d}>{d}</option>
                  ))}
                </select>
                <Input list="mongo-roles" className="h-6 w-48 text-xs" value={pick} placeholder={tr("users.roleName")} onChange={(e) => setPick(e.target.value)} />
                <datalist id="mongo-roles">
                  {mongoRoles.map((r) => (
                    <option key={r} value={r} />
                  ))}
                </datalist>
              </>
            ) : (
              <select className="h-6 min-w-48 rounded-md border border-input-border bg-input px-1 text-xs" value={pick} onChange={(e) => setPick(e.target.value)}>
                <option value="">{tr("users.chooseRole")}</option>
                {candidates!.map((c) => (
                  <option key={c.id} value={c.id}>
                    {c.id}
                  </option>
                ))}
              </select>
            )}
            {kind !== "mongodb" && (
              <label className="flex items-center gap-1 text-[12px]">
                <input type="checkbox" checked={admin} onChange={(e) => setAdmin(e.target.checked)} />
                WITH ADMIN OPTION
              </label>
            )}
            <Button
              size="sm"
              variant="secondary"
              disabled={!pick.trim()}
              onClick={() => {
                const role = kind === "mongodb" ? { name: pick.trim(), db: pickDb } : roleKey(pick);
                onPending((pd) => setMember(pd, { key: p.key, role, grant: true, admin, toRole }, false, false));
                setPick("");
                setAdmin(false);
              }}
            >
              <Plus />
              {tr("users.grant")}</Button>
          </div>
        )}
      </section>
      {(kind === "postgres" || kind === "mysql" || (kind === "mongodb" && p.kind === "role")) && (
        <section>
          <h3 className="mb-1.5 font-medium">{tr("users.with", { id: p.id, membersWord: kind === "mongodb" ? tr("users.usersAndRolesTitle") : tr("users.members") })}</h3>
          <table className="w-full max-w-[720px] border-collapse">
            <tbody>
              {members.map((m) => roleRow(m, false, m.member, false))}
              {members.length === 0 && (
                <tr>
                  <td className="py-1 text-muted-foreground">{tr("users.none")}</td>
                </tr>
              )}
            </tbody>
          </table>
        </section>
      )}
    </div>
  );
}

// ---- Privileges -------------------------------------------------------------------------------

function PrivsPage(props: {
  kind: DbKind;
  s: Shown;
  list: UserList;
  catalog: ObjectCatalog | null;
  catalogDb: string | null;
  onCatalogDb: (d: string | null) => void;
  loading: boolean;
  /** Request → matrix painted. */
  shownMs?: number;
  error: DbError | null;
  onRetry: () => void;
  pending: Pending;
  onPending: (fn: (p: Pending) => Pending) => void;
  canEdit: boolean;
  expanded: Record<string, string[] | undefined>;
  loadingColumns: Set<string>;
  onToggleColumns: (o: DbObject) => void;
  currentUser: string | null;
}) {
  const { kind, s, list, catalog, catalogDb, onCatalogDb } = props;
  const [sub, setSub] = useState<"objects" | "defaults" | "rolePrivs">("objects");
  const subs = [
    { id: "objects" as const, label: kind === "mongodb" ? tr("users.databasesRoles") : tr("users.objectPrivileges"), show: true },
    { id: "defaults" as const, label: tr("users.defaultPrivilegesObjectsCreatedLater"), show: kind === "postgres" },
    { id: "rolePrivs" as const, label: tr("users.rolePrivilegesResourceActions"), show: kind === "mongodb" && s.p.kind === "role" },
  ].filter((x) => x.show);
  const subNow = subs.some((x) => x.id === sub) ? sub : "objects";
  const dbPicker =
    kind === "postgres" || kind === "mysql" ? (
      <select
        className="h-6 rounded-md border border-input-border bg-input px-1 text-xs"
        value={catalogDb ?? ""}
        onChange={(e) => onCatalogDb(e.target.value || null)}
        title={kind === "postgres" ? tr("users.postgreSQLStoresPrivilegesPerDatabas") : tr("users.globalPerDatabasePrivilegesChoose")}
      >
        {kind === "mysql" && <option value="">{tr("users.globalAllDatabases")}</option>}
        {list.databases.map((d) => (
          <option key={d} value={d}>
            {d}
          </option>
        ))}
      </select>
    ) : null;
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      {subs.length > 1 && (
        <div className="flex shrink-0 gap-1 border-b border-border px-3 py-1">
          {subs.map((x) => (
            <button key={x.id} className={cn("rounded-md px-2 py-0.5 text-[12px]", subNow === x.id ? "bg-active text-foreground" : "text-muted-foreground hover:text-foreground")} onClick={() => setSub(x.id)}>
              {x.label}
            </button>
          ))}
        </div>
      )}
      {catalog && <Notices notices={catalog.notices} />}
      {props.error ? (
        <ErrorBox error={props.error} onRetry={props.onRetry} />
      ) : !catalog ? (
        <div className="flex flex-1 items-center justify-center gap-2 text-[12.5px] text-muted-foreground">
          <Loader2 className="size-4 animate-spin" />
          {tr("users.readingObjectsPrivileges")}</div>
      ) : subNow === "objects" ? (
        <PrivilegeMatrix
          kind={kind}
          catalog={catalog}
          principal={{ id: s.p.id, key: s.p.key, role: s.p.kind === "role" }}
          pending={props.pending}
          onPending={props.onPending}
          canEdit={props.canEdit && !s.p.system}
          expanded={props.expanded}
          loadingColumns={props.loadingColumns}
          onToggleColumns={props.onToggleColumns}
          toolbar={
            <>
              {dbPicker}
              {props.loading && <Loader2 className="size-3.5 animate-spin text-muted-foreground" />}
              <span className="text-[11px] whitespace-nowrap text-faint-foreground" title={tr("users.serverRead")}>
                {catalog.tookMs.toFixed(0)} ms{props.shownMs !== undefined && tr("users.shownShownms", { shownMs: props.shownMs.toFixed(0) })}
              </span>
            </>
          }
        />
      ) : subNow === "defaults" ? (
        <DefaultPrivs s={s} list={list} catalog={catalog} pending={props.pending} onPending={props.onPending} canEdit={props.canEdit} currentUser={props.currentUser} toolbar={dbPicker} />
      ) : (
        <RolePrivs s={s} catalog={catalog} pending={props.pending} onPending={props.onPending} canEdit={props.canEdit} list={list} />
      )}
    </div>
  );
}

function DefaultPrivs({
  s,
  list,
  catalog,
  pending,
  onPending,
  canEdit,
  currentUser,
  toolbar,
}: {
  s: Shown;
  list: UserList;
  catalog: ObjectCatalog;
  pending: Pending;
  onPending: (fn: (p: Pending) => Pending) => void;
  canEdit: boolean;
  currentUser: string | null;
  toolbar: ReactNode;
}) {
  const pid = s.p.id;
  const rows = catalog.defaultAcls.flatMap((d) => d.acl.filter((a) => a.grantee === pid).map((a) => ({ d, a })));
  const schemas = catalog.objects.filter((o) => o.kind === "schema").map((o) => o.name ?? "");
  const [creator, setCreator] = useState(currentUser ?? "");
  const [schema, setSchema] = useState("");
  const [type, setType] = useState<string>("TABLES");
  const [privs, setPrivs] = useState<string[]>(["SELECT"]);
  const [option, setOption] = useState(false);
  const mine = pending.defaultPrivs.filter((c) => keyId(c.key) === pid);
  const add = (grant: boolean, d: { creator: string; schema: string | null; objectType: string; privileges: string[]; grantOption?: boolean }) =>
    onPending((p) => ({ ...p, defaultPrivs: [...p.defaultPrivs, { op: "defaultPrivileges", key: s.p.key, grant, database: catalog.database, grantOption: false, ...d }] }));
  return (
    <div className="min-h-0 flex-1 space-y-4 overflow-auto px-4 py-3 text-[12.5px]">
      <div className="flex items-center gap-2">
        {toolbar}
        <span className="text-muted-foreground">{tr("users.alterDEFAULTPRIVILEGESPrivilegesGran", { pid })}</span>
      </div>
      <table className="w-full max-w-[860px] border-collapse">
        <thead className="text-left text-[11px] text-muted-foreground">
          <tr className="border-b border-border">
            <th className="py-1 font-normal">{tr("users.created")}</th>
            <th className="font-normal">{tr("common.schemaLabel")}</th>
            <th className="font-normal">{tr("users.objectType")}</th>
            <th className="font-normal">{tr("users.privileges")}</th>
            <th className="w-20" />
          </tr>
        </thead>
        <tbody>
          {rows.map(({ d, a }, i) => (
            <tr key={i} className="border-b border-border/50">
              <td className="py-1 font-mono">{d.creator}</td>
              <td className="font-mono">{d.schema ?? tr("users.all")}</td>
              <td>{d.objectType}</td>
              <td className="font-mono">
                {a.privs.map((x) => `${x}${a.grantable?.includes(x) ? "*" : ""}`).join(", ")}
              </td>
              <td className="text-right">
                <Button size="sm" variant="ghost" className="text-destructive" disabled={!canEdit} onClick={() => add(false, { creator: d.creator, schema: d.schema, objectType: d.objectType, privileges: a.privs })}>
                  {tr("users.revoke")}</Button>
              </td>
            </tr>
          ))}
          {mine.map((c, i) => (
            <tr key={`p${i}`} className={cn("border-b border-border/50", c.grant ? "bg-primary/8" : "bg-destructive/8")}>
              <td className="py-1 font-mono">{c.creator}</td>
              <td className="font-mono">{c.schema ?? tr("users.all")}</td>
              <td>{c.objectType}</td>
              <td className="font-mono">
                {c.grant ? "+" : "−"} {c.privileges.join(", ")}
                {c.grantOption ? tr("users.grantable") : ""}
              </td>
              <td className="text-right">
                <Button size="sm" variant="ghost" onClick={() => onPending((p) => ({ ...p, defaultPrivs: p.defaultPrivs.filter((x) => x !== c) }))}>
                  {tr("users.undo")}</Button>
              </td>
            </tr>
          ))}
          {rows.length + mine.length === 0 && (
            <tr>
              <td colSpan={5} className="py-2 text-muted-foreground">
                {tr("users.noDefaultPrivileges")}</td>
            </tr>
          )}
        </tbody>
      </table>
      {canEdit && (
        <div className="max-w-[860px] space-y-2 rounded-md border border-border p-2.5">
          <div className="flex flex-wrap items-center gap-2">
            <span className="text-muted-foreground">{tr("users.objectsCreatedLaterPrefix")}</span>
            <select className="h-6 rounded-md border border-input-border bg-input px-1 text-xs" value={creator} onChange={(e) => setCreator(e.target.value)}>
              {list.principals
                .filter((p) => !p.system)
                .map((p) => (
                  <option key={p.id}>{p.id}</option>
                ))}
            </select>
            <span className="text-muted-foreground">{tr("users.createsLater")}</span>
            <select className="h-6 rounded-md border border-input-border bg-input px-1 text-xs" value={schema} onChange={(e) => setSchema(e.target.value)}>
              <option value="">{tr("users.allSchemas")}</option>
              {schemas.map((x) => (
                <option key={x}>{x}</option>
              ))}
            </select>
            <span className="text-muted-foreground">{tr("users.type")}</span>
            <select
              className="h-6 rounded-md border border-input-border bg-input px-1 text-xs"
              value={type}
              onChange={(e) => {
                setType(e.target.value);
                setPrivs([PG_DEFAULT_PRIVS[e.target.value][0]]);
              }}
            >
              {PG_DEFAULT_OBJECT_TYPES.map((t) => (
                <option key={t}>{t}</option>
              ))}
            </select>
          </div>
          <div className="flex flex-wrap items-center gap-3">
            {PG_DEFAULT_PRIVS[type].map((x) => (
              <label key={x} className="flex items-center gap-1 font-mono text-[12px]">
                <input type="checkbox" checked={privs.includes(x)} onChange={(e) => setPrivs((cur) => (e.target.checked ? [...cur, x] : cur.filter((y) => y !== x)))} />
                {x}
              </label>
            ))}
            <label className="flex items-center gap-1 text-[12px]">
              <input type="checkbox" checked={option} onChange={(e) => setOption(e.target.checked)} />
              WITH GRANT OPTION
            </label>
            <Button
              size="sm"
              variant="secondary"
              disabled={!creator || !privs.length || (type === "SCHEMAS" && !!schema)}
              title={type === "SCHEMAS" && schema ? tr("users.schemasOnlySetAllSchemas") : undefined}
              onClick={() => add(true, { creator, schema: schema || null, objectType: type, privileges: privs, grantOption: option })}
            >
              <Plus />
              {tr("users.addPending")}</Button>
          </div>
        </div>
      )}
    </div>
  );
}

function RolePrivs({ s, catalog, pending, onPending, canEdit, list }: { s: Shown; catalog: ObjectCatalog; pending: Pending; onPending: (fn: (p: Pending) => Pending) => void; canEdit: boolean; list: UserList }) {
  const actions = catalog.columns.find((c) => c.kind === "collection")?.privileges ?? [];
  const [db, setDb] = useState(s.p.key.db ?? "admin");
  const [coll, setColl] = useState("");
  const [cluster, setCluster] = useState(false);
  const [picked, setPicked] = useState<string[]>(["find"]);
  const current = s.p.privileges ?? [];
  const mine = pending.rolePrivs.filter((c) => keyId(c.key) === s.p.id);
  const res = (p: MongoPrivilege) => (p.cluster ? "cluster" : p.anyResource ? "anyResource" : `${p.db || tr("users.allDatabases")}.${p.collection || tr("users.allCollections")}`);
  const change = (grant: boolean, privileges: MongoPrivilege[]) => {
    if (s.draft) {
      const id = keyId(s.draft.key);
      onPending((p) => ({
        ...p,
        creates: p.creates.map((c) =>
          keyId(c.key) === id ? { ...c, privileges: grant ? [...c.privileges, ...privileges] : c.privileges.filter((x) => !privileges.includes(x)) } : c,
        ),
      }));
      return;
    }
    onPending((p) => ({ ...p, rolePrivs: [...p.rolePrivs, { op: "rolePrivileges", key: s.p.key, grant, privileges }] }));
  };
  return (
    <div className="min-h-0 flex-1 space-y-4 overflow-auto px-4 py-3 text-[12.5px]">
      <table className="w-full max-w-[860px] border-collapse">
        <thead className="text-left text-[11px] text-muted-foreground">
          <tr className="border-b border-border">
            <th className="py-1 font-normal">resource</th>
            <th className="font-normal">actions</th>
            <th className="w-20" />
          </tr>
        </thead>
        <tbody>
          {current.map((p, i) => (
            <tr key={i} className="border-b border-border/50">
              <td className="py-1 font-mono">{res(p)}</td>
              <td className="font-mono">{p.actions.join(", ")}</td>
              <td className="text-right">
                {!s.draft && (
                  <Button size="sm" variant="ghost" className="text-destructive" disabled={!canEdit} onClick={() => change(false, [p])}>
                    {tr("users.remove")}</Button>
                )}
                {s.draft && (
                  <Button size="sm" variant="ghost" onClick={() => change(false, [p])}>
                    {tr("users.remove")}</Button>
                )}
              </td>
            </tr>
          ))}
          {mine.map((c, i) => (
            <tr key={`p${i}`} className={cn("border-b border-border/50", c.grant ? "bg-primary/8" : "bg-destructive/8")}>
              <td className="py-1 font-mono">{c.privileges.map(res).join("; ")}</td>
              <td className="font-mono">
                {c.grant ? "+" : "−"} {c.privileges.map((p) => p.actions.join(", ")).join("; ")}
              </td>
              <td className="text-right">
                <Button size="sm" variant="ghost" onClick={() => onPending((p) => ({ ...p, rolePrivs: p.rolePrivs.filter((x) => x !== c) }))}>
                  {tr("users.undo")}</Button>
              </td>
            </tr>
          ))}
          {current.length + mine.length === 0 && (
            <tr>
              <td colSpan={3} className="py-2 text-muted-foreground">
                {tr("users.roleHasNoPrivilegesOwn")}</td>
            </tr>
          )}
        </tbody>
      </table>
      {canEdit && (
        <div className="max-w-[860px] space-y-2 rounded-md border border-border p-2.5">
          <div className="flex flex-wrap items-center gap-2">
            <label className="flex items-center gap-1">
              <input type="checkbox" checked={cluster} onChange={(e) => setCluster(e.target.checked)} />
              cluster
            </label>
            {!cluster && (
              <>
                <select className="h-6 rounded-md border border-input-border bg-input px-1 text-xs" value={db} onChange={(e) => setDb(e.target.value)}>
                  <option value="">{tr("users.allDatabases")}</option>
                  {[...new Set(["admin", ...list.databases])].map((d) => (
                    <option key={d}>{d}</option>
                  ))}
                </select>
                <Input className="h-6 w-48 text-xs" placeholder={tr("users.collectionEmptyAllCollections")} value={coll} onChange={(e) => setColl(e.target.value)} />
              </>
            )}
          </div>
          <div className="grid grid-cols-[repeat(auto-fill,minmax(210px,1fr))] gap-x-3 gap-y-0.5">
            {actions.map((a) => (
              <label key={a} className="flex min-w-0 items-center gap-1 font-mono text-[11.5px]" title={a}>
                <input type="checkbox" checked={picked.includes(a)} onChange={(e) => setPicked((cur) => (e.target.checked ? [...cur, a] : cur.filter((x) => x !== a)))} />
                <span className="truncate">{a}</span>
              </label>
            ))}
          </div>
          <Button
            size="sm"
            variant="secondary"
            disabled={!picked.length}
            onClick={() => change(true, [cluster ? { cluster: true, actions: picked } : { db, collection: coll.trim(), actions: picked }])}
          >
            <Plus />
            {tr("users.addPending")}</Button>
        </div>
      )}
    </div>
  );
}

// ---- Redis rules ------------------------------------------------------------------------------

function RulesBox({ label, hint, value, onChange, disabled }: { label: string; hint: string; value: string[] | undefined; onChange: (v: string[]) => void; disabled: boolean }) {
  const [text, setText] = useState((value ?? []).join("\n"));
  const last = useRef(value);
  useEffect(() => {
    if (JSON.stringify(last.current) !== JSON.stringify(value) && JSON.stringify(splitRules(text)) !== JSON.stringify(value ?? [])) setText((value ?? []).join("\n"));
    last.current = value;
  }, [value, text]);
  return (
    <div>
      <div className="mb-1 text-[12px] font-medium">{label}</div>
      <textarea
        className="h-28 w-full rounded-md border border-input-border bg-input p-1.5 font-mono text-[11.5px]"
        spellCheck={false}
        disabled={disabled}
        value={text}
        onChange={(e) => {
          setText(e.target.value);
          onChange(splitRules(e.target.value));
        }}
      />
      <div className="text-[11px] text-faint-foreground">{hint}</div>
    </div>
  );
}

function RedisRules({ s, attrs, canEdit, onAttr, openedId }: { s: Shown; attrs: Attrs; canEdit: boolean; onAttr: <K extends keyof Attrs>(k: K, v: Attrs[K]) => void; openedId: string }) {
  const [line, setLine] = useState("GET app:1");
  const [dry, setDry] = useState<{ text: string; ok: boolean } | null>(null);
  const warnings = redisWarnings(attrs);
  // Reset the boxes when another user is picked.
  return (
    <div key={s.p.id} className="min-h-0 flex-1 space-y-3 overflow-auto px-4 py-3 text-[12.5px]">
      {warnings.map((w) => (
        <div key={w} className="flex items-center gap-1.5 rounded-md bg-warning/10 px-2.5 py-1.5 text-warning">
          <AlertTriangle className="size-3.5" />
          {w}
        </div>
      ))}
      <div className="grid max-w-[980px] grid-cols-[repeat(auto-fill,minmax(14rem,1fr))] gap-3">
        <RulesBox label={tr("users.commandsCategories")} hint={tr("users.readDangerousGetConfigSet")} value={attrs.commands} onChange={(v) => onAttr("commands", v)} disabled={!canEdit} />
        <RulesBox label={tr("users.keyPatterns")} hint={tr("users.appReadWriteRRead")} value={attrs.keys} onChange={(v) => onAttr("keys", v)} disabled={!canEdit} />
        <RulesBox label={tr("users.channelsPubSub")} hint={tr("users.newsAllchannels")} value={attrs.channels} onChange={(v) => onAttr("channels", v)} disabled={!canEdit} />
      </div>
      {(attrs.selectors?.length ?? 0) > 0 && (
        <div>
          <div className="mb-1 text-[12px] font-medium">{tr("users.selectorsReadOnly")}</div>
          <pre className="selectable rounded-md bg-muted p-2 font-mono text-[11.5px]">{attrs.selectors!.join("\n")}</pre>
        </div>
      )}
      {!s.draft && (
        <div className="max-w-[980px] rounded-md border border-border p-2.5">
          <div className="mb-1.5 text-[12px] font-medium">{tr("users.tryACLDRYRUNUsingServers")}</div>
          <form
            className="flex items-center gap-1.5"
            onSubmit={(e) => {
              e.preventDefault();
              usersApi
                .dryRun(openedId, s.p.key.name, line)
                .then((t) => setDry({ text: t, ok: t === "OK" }))
                .catch((err) => setDry({ text: toDbError(err).message, ok: false }));
            }}
          >
            <Input className="h-6 w-80 font-mono text-xs" value={line} onChange={(e) => setLine(e.target.value)} />
            <Button size="sm" variant="secondary" type="submit">
              {tr("users.check")}</Button>
            {dry && <span className={cn("font-mono text-[12px]", dry.ok ? "text-success" : "text-destructive")}>{dry.ok ? tr("users.allowed") : dry.text}</span>}
          </form>
        </div>
      )}
    </div>
  );
}

// ---- Effective --------------------------------------------------------------------------------

/** Nodes answer in parallel: list the per-node results by address (stable, so each node keeps its statement order). */
function byNode<T extends { node?: string | null }>(steps: T[]): T[] {
  return [...steps].sort((a, b) => (a.node ?? "").localeCompare(b.node ?? "", undefined, { numeric: true }));
}

function EffectivePage({
  kind,
  s,
  eff,
  loading,
  error,
  databases,
  db,
  onDb,
  onRetry,
}: {
  kind: DbKind;
  s: Shown;
  eff: Effective | null;
  loading: boolean;
  error: DbError | null;
  databases: string[];
  db: string | null;
  onDb: (d: string) => void;
  onRetry: () => void;
}) {
  const [search, setSearch] = useState("");
  const [onlyDirect, setOnlyDirect] = useState(false);
  const [raw, setRaw] = useState(false);
  const rows = useMemo(() => (eff ? groupByObject(filterEffective(eff.rows, search, onlyDirect)) : []), [eff, search, onlyDirect]);
  if (s.draft) return <div className="p-4 text-[12.5px] text-muted-foreground">{tr("users.effectivePrivilegesViewedAfterChange")}</div>;
  if (error) return <ErrorBox error={error} onRetry={onRetry} />;
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex shrink-0 flex-wrap items-center gap-x-2 gap-y-1 border-b border-border px-3 py-1.5 whitespace-nowrap">
        {kind === "postgres" && (
          <select className="h-6 rounded-md border border-input-border bg-input px-1 text-xs" value={db ?? ""} onChange={(e) => onDb(e.target.value)}>
            {databases.map((d) => (
              <option key={d}>{d}</option>
            ))}
          </select>
        )}
        <div className="relative w-56">
          <Search className="pointer-events-none absolute top-1.5 left-2 size-3.5 text-faint-foreground" />
          <Input value={search} onChange={(e) => setSearch(e.target.value)} placeholder={tr("users.searchObjectsPrivilegesRoles")} className="h-6 pl-7 text-xs" />
        </div>
        <label className="flex items-center gap-1 text-[11.5px] text-muted-foreground">
          <input type="checkbox" checked={onlyDirect} onChange={(e) => setOnlyDirect(e.target.checked)} />
          {tr("users.onlyDirectGrants")}</label>
        {eff?.raw && (
          <Button size="sm" variant={raw ? "secondary" : "ghost"} onClick={() => setRaw((r) => !r)}>
            {eff.rawLabel ?? tr("users.rawOutput")}
          </Button>
        )}
        {loading && <Loader2 className="size-3.5 animate-spin text-muted-foreground" />}
        {eff && <span className="ml-auto text-[11px] text-faint-foreground">{tr("users.itemsMs", { rowsCount: eff.rows.length, tookMs: eff.tookMs.toFixed(0) })}</span>}
      </div>
      {eff && <Notices notices={eff.notices} />}
      {eff?.notes.map((n) => (
        <Banner key={n} tone="muted">
          {n}
        </Banner>
      ))}
      {raw && eff?.raw ? (
        <div className="relative min-h-0 flex-1 overflow-auto p-3">
          <Button size="sm" variant="ghost" className="absolute top-3 right-3" onClick={() => copy(eff.raw!)}>
            <Copy />
            {tr("common.copy")}</Button>
          <pre className="selectable font-mono text-[11.5px] leading-[18px] whitespace-pre-wrap">{eff.raw}</pre>
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-auto px-3 py-2">
          {!eff && loading && <div className="text-[12.5px] text-muted-foreground">{tr("grid.reading")}</div>}
          {eff && rows.length === 0 && <div className="text-[12.5px] text-muted-foreground">{tr("users.noPrivileges", { matching: search || onlyDirect ? tr("users.matching") : "" })}</div>}
          <table className="w-full table-fixed border-collapse text-[12.5px]">
            <tbody>
              {rows.slice(0, 2000).map((g) => (
                <EffGroup key={objKey(g.object)} g={g} />
              ))}
            </tbody>
          </table>
          {rows.length > 2000 && <div className="py-2 text-[12px] text-muted-foreground">{tr("users.onlyFirst2000Objects")}</div>}
        </div>
      )}
    </div>
  );
}

function EffGroup({ g }: { g: ReturnType<typeof groupByObject>[number] }) {
  return (
    <>
      {g.rows.map((r, i) => (
        <tr key={i} className="border-b border-border/40 align-top">
          <td className="w-[32%] truncate py-1 pr-3 font-mono" title={i === 0 ? objLabel(g.object) : undefined}>{i === 0 ? objLabel(g.object) : ""}</td>
          <td className="w-[26%] truncate py-1 pr-3 font-mono" title={r.privilege}>{r.privilege}</td>
          <td className="py-1">
            <div className="flex flex-wrap gap-1">
              {r.via.map((v, j) => (
                <span
                  key={j}
                  className={cn(
                    "rounded-[3px] px-1.5 text-[11px] whitespace-nowrap",
                    v.kind === "direct" ? "bg-primary/15 text-primary" : v.kind === "owner" ? "bg-success/15 text-success" : "bg-muted-foreground/12 text-muted-foreground",
                    !v.active && "line-through opacity-60",
                  )}
                  title={[v.path?.length ? tr("users.path", { path: v.path.join(" → ") }) : "", v.active ? "" : tr("users.notEffectRoleIsntActive"), v.grantable ? tr("users.grantableHeader") : ""].filter(Boolean).join("\n")}
                >
                  {viaLabel(v)}
                  {v.path && v.path.length > 1 && tr("users.pathInParens", { path: v.path.join(" → ") })}
                  {v.grantable && tr("users.grantableInline")}
                </span>
              ))}
            </div>
          </td>
        </tr>
      ))}
    </>
  );
}

// ---- Pending ----------------------------------------------------------------------------------

function PendingBar({ changes, ticks }: { changes: Change[]; ticks: number }) {
  const [open, setOpen] = useState(false);
  const items = useMemo(() => changes.map(summarizeChange), [changes]);
  return (
    <div className="shrink-0 border-t border-border bg-muted/50">
      <button className="flex w-full items-center gap-1.5 px-3 py-1 text-left text-[12px]" onClick={() => setOpen((o) => !o)} aria-expanded={open}>
        <Check className="size-3.5 shrink-0 text-primary" />
        <span className="shrink-0 whitespace-nowrap">{changeCountText(changes.length, ticks, tr("users.pendingSuffix"))}</span>
        <span className="min-w-0 truncate text-muted-foreground">{items.slice(0, 3).map((t) => t.text).join(tr("common.semiSep"))}{items.length > 3 ? "…" : ""}</span>
        <span className="ml-auto shrink-0 text-[11px] whitespace-nowrap text-muted-foreground">{open ? tr("explain.collapse") : tr("explain.expand")}</span>
      </button>
      {open && (
        <ul className="selectable max-h-40 overflow-auto px-3 pb-2 text-[12px]">
          {items.map((t, i) => (
            <li key={i} className={cn("py-0.5", t.drop && "text-destructive")}>
              {t.text}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
