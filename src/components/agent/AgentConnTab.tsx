// The connection dialog's "AI agent" tab (1.7.0): the level, sensitive columns / fields / keys
// (suggested by name, applied only when the owner confirms), and the agent's own read-only
// account (one click: SQL preview first, production asks for the database name). Saved as
// soon as it changes, apart from the connection's 保存. Loaded the first time the tab opens.
import { AlertTriangle, Check, KeyRound, Loader2, RefreshCw, Sparkles, X } from "lucide-react";
import { useEffect, useState } from "react";

import { accountResult, accountSummary } from "@/components/agent/accountResult";
import { showPlan, showResult, UsersDialogs } from "@/components/users/dialogs";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { Input } from "@/components/ui/input";
import { agentApi, type AccountPlan, type AgentLevel, type ConnAgentInfo, type DerivedSensitive, type Sensitive, type SyncInfo } from "@/lib/agent";
import { dismissKey, levelChoices, parseSensitive, sameSensitive, sensitiveText, syncReason } from "@/lib/agentText";
import { toDbError } from "@/lib/api";
import type { DbKind, Environment } from "@/lib/types";
import { cn } from "@/lib/utils";
import { useAgent } from "@/stores/agent";
import { useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import { tr, trx } from "@/i18n";

const PLACEHOLDER: Record<DbKind, string> = {
  get postgres() { return tr("agent.tableColumnSchemaTableColumn"); },
  get mysql() { return tr("agent.tableColumnEGUsers"); },
  get sqlite() { return tr("agent.tableColumnEGUsers"); },
  get mongodb() { return tr("agent.collectionFieldPathEG"); },
  get redis() { return tr("agent.keyPatternEGSession"); },
};

export default function AgentConnTab({ connId, kind, environment }: { connId: string; kind: DbKind; environment: Environment }) {
  const enabled = useAgent((s) => !!s.status?.enabled);
  const usersTabActive = useTabs((s) => s.tabs.find((t) => t.id === s.activeId)?.kind === "users");
  const [info, setInfo] = useState<ConnAgentInfo | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [adding, setAdding] = useState("");
  const [suggested, setSuggested] = useState<{ item: Sensitive; on: boolean }[] | null>(null);
  const [suggesting, setSuggesting] = useState(false);
  const [busy, setBusy] = useState(false);
  const [user, setUser] = useState(kind === "redis" ? "dbclient_agent" : "dbclient_agent_ro");
  const [own, setOwn] = useState<{ user: string; password: string } | null>(null);
  const [flash, setFlash] = useState<string | null>(null);
  const [power, setPower] = useState<string | null>(null);
  const [sync, setSync] = useState<SyncInfo | null>(null);
  const [syncRound, setSyncRound] = useState(0);
  const [partial, setPartial] = useState(false);
  const [derived, setDerived] = useState<DerivedSensitive | null>(null);

  useEffect(() => {
    agentApi.accessGet(connId).then(setInfo, (e) => setError(toDbError(e).message));
  }, [connId]);

  // Without a dedicated account, agents use the connection's own: say so when it can do
  // more than read (superuser, the database's owner…). Silent when the check fails.
  const hasAccount = !!info?.access.account;
  useEffect(() => {
    if (kind === "sqlite" || hasAccount) return setPower(null);
    let live = true;
    agentApi.accountPower(connId).then(
      (p) => live && setPower(p),
      () => {},
    );
    return () => {
      live = false;
    };
  }, [connId, kind, hasAccount]);

  // A dedicated PostgreSQL / MySQL account gets SELECT only on the non-sensitive columns of
  // tables with sensitive ones: after the owner changes the marks, or tables are added, the
  // grants need a sync. Checked again whenever the marks change, and when the app finds a
  // stale account while this page is open (the periodic scan, an agent's permission error).
  // Silent when the check fails.
  const sqlAccount = hasAccount && (kind === "postgres" || kind === "mysql");
  const marks = JSON.stringify(info?.access.sensitive ?? []);
  const pending = useAgent((s) => s.status?.needsSync?.find((n) => n.connId === connId)?.changes ?? 0);
  useEffect(() => {
    if (!sqlAccount) return setSync(null);
    let live = true;
    agentApi.accountSyncCheck(connId).then(
      (s) => live && setSync(s),
      () => live && setSync(null),
    );
    return () => {
      live = false;
    };
  }, [connId, sqlAccount, marks, syncRound, pending]);

  // Other copies of the marked columns the database keeps (partitions, generated columns,
  // full-text indexes): hidden automatically, listed so the owner knows. Silent on failure.
  useEffect(() => {
    if (kind === "mongodb" || kind === "redis" || marks === "[]") return setDerived(null);
    let live = true;
    agentApi.sensitiveDerived(connId).then(
      (d) => live && setDerived(d),
      () => live && setDerived(null),
    );
    return () => {
      live = false;
    };
  }, [connId, kind, marks]);

  const fail = (e: unknown) => setError(toDbError(e).message);
  const save = async (level: AgentLevel, sensitive: Sensitive[], dismissed?: string[]) => {
    try {
      setInfo(await agentApi.accessSet(connId, level, sensitive, dismissed));
      setError(null);
      return true;
    } catch (e) {
      fail(e);
      return false;
    }
  };

  if (!info) {
    return <div className="py-6 text-center text-xs text-muted-foreground">{error ?? tr("agent.loading")}</div>;
  }
  const level = info.access.level;
  const sensitive = info.access.sensitive;
  const choices = levelChoices(kind, environment);

  const add = async () => {
    const item = parseSensitive(adding, kind);
    if (!item) {
      setError(tr("agent.wrongFormat", { PLACEHOLDER: PLACEHOLDER[kind] }));
      return;
    }
    if (sensitive.some((s) => sameSensitive(s, item))) return setAdding("");
    if (await save(level, [...sensitive, item])) setAdding("");
  };

  const suggest = async () => {
    setSuggesting(true);
    try {
      const list = await agentApi.sensitiveSuggest(connId);
      setSuggested(list.map((item) => ({ item, on: true })));
      setError(null);
    } catch (e) {
      fail(e);
    } finally {
      setSuggesting(false);
    }
  };

  const applySuggested = async () => {
    if (!suggested) return;
    const on = suggested.filter((s) => s.on).map((s) => s.item);
    const off = suggested.filter((s) => !s.on).map((s) => dismissKey(s.item));
    const next = [...sensitive, ...on.filter((i) => !sensitive.some((s) => sameSensitive(s, i)))];
    if (await save(level, next, [...(info.access.dismissed ?? []), ...off])) setSuggested(null);
  };

  // Preview, confirm (production: type the name), run: creating the account and syncing its
  // grants go the same way (1.5.0's users preview).
  const runPlan = async (load: () => Promise<AccountPlan>, summary: (p: AccountPlan) => string[], done: (p: AccountPlan) => string, failTitle: string) => {
    setBusy(true);
    let plan;
    try {
      plan = await load();
    } catch (e) {
      setBusy(false);
      return fail(e);
    }
    setBusy(false);
    const confirmName = plan.database ?? info.name;
    let optional: number[] = [];
    const ok = await showPlan({
      plan: plan.plan,
      connName: info.name,
      prod: environment === "prod",
      typeToConfirm: environment === "prod" ? confirmName : null,
      typeLabel: plan.database ? tr("users.typeDatabaseName") : tr("users.typeConnectionName"),
      previewOnly: false,
      summary: accountSummary(plan, summary(plan)),
      edits: 1,
      optional: plan.optional,
      onOptional: (picked) => (optional = picked),
    });
    if (!ok) {
      void agentApi.accountCancel(plan.token).catch(() => {});
      return;
    }
    setBusy(true);
    try {
      const out = await agentApi.accountApply(plan.token, optional);
      const result = accountResult(out, kind === "mysql", done(plan), failTitle);
      if ("flash" in result) {
        setPartial(false);
        setFlash(result.flash);
        setError(null);
      } else {
        if (result.partial !== null) setPartial(result.partial);
        if (out.ok) setError(null);
        await showResult({ title: result.title, message: result.message, ok: result.ok, steps: result.steps });
      }
      setInfo(await agentApi.accessGet(connId));
    } catch (e) {
      fail(e);
    } finally {
      setBusy(false);
      setSyncRound((n) => n + 1);
    }
  };

  const createAccount = () =>
    runPlan(
      () => agentApi.accountPlan(connId, user.trim()),
      (p) => [tr("agent.createReadOnlyAccount", { user: p.user }), tr("agent.randomPasswordStoredKeychainNever")],
      (p) => tr("agent.createdAgentConnectsNow", { user: p.user }),
      tr("agent.createFailed"),
    );

  const syncAccount = () =>
    runPlan(
      () => agentApi.accountSyncPlan(connId),
      (p) => [tr("agent.syncPrivilegesSensitiveColumnsArent", { user: p.user })],
      (p) => tr("agent.privilegesSynced", { user: p.user }),
      tr("agent.syncFailed"),
    );

  const useOwn = async () => {
    if (!own) return;
    setBusy(true);
    try {
      await agentApi.accountSet(connId, own.user, own.password);
      setOwn(null);
      setInfo(await agentApi.accessGet(connId));
      setFlash(tr("agent.agentConnectsNow", { user: own.user }));
      setError(null);
    } catch (e) {
      fail(e);
    } finally {
      setBusy(false);
    }
  };

  const clearAccount = async () => {
    const ok = await confirmAction({
      title: tr("agent.stopUsingOwnAccount"),
      message: tr("agent.agentGoesBackConnectionsOwn"),
      confirmLabel: tr("agent.stopUsing"),
    });
    if (!ok) return;
    try {
      await agentApi.accountClear(connId);
      setInfo(await agentApi.accessGet(connId));
    } catch (e) {
      fail(e);
    }
  };

  const section = "flex flex-col gap-1.5 border-t border-border/70 pt-3";
  return (
    <div className="flex flex-col gap-3 text-[12.5px]">
      {!usersTabActive && <UsersDialogs />}
      {!enabled && (
        <div className="rounded-md bg-muted px-2.5 py-1.5 text-xs text-muted-foreground">
          {tr("agent.aiAgentAccessIsntYet")}<button type="button" className="ml-1 text-primary hover:underline" onClick={() => useUi.getState().openSettings("agent")}>
            {tr("agent.goSettings")}</button>
        </div>
      )}
      <div className="flex flex-col gap-1.5" role="radiogroup" aria-label={tr("agent.agentAccess")}>
        {choices.map((c) => (
          <label key={c.value} className={cn("flex w-fit items-start gap-2.5", c.disabled && "opacity-60")} title={c.disabled ?? undefined}>
            <input
              type="radio"
              name="agent-level"
              className="mt-0.5 accent-primary"
              checked={level === c.value}
              disabled={!!c.disabled}
              onChange={() => void save(c.value, sensitive)}
            />
            <span>
              {c.label}
              <span className="mt-0.5 block text-xs text-muted-foreground">{c.disabled ?? c.hint}</span>
            </span>
          </label>
        ))}
        <span className="text-[11.5px] text-muted-foreground">{tr("agent.changesTakeEffectImmediatelyNo")}</span>
      </div>

      <div className={section}>
        <div className="flex items-center gap-2">
          <span className="font-medium">{kind === "redis" ? tr("agent.hiddenKeys") : kind === "mongodb" ? tr("agent.hiddenFields") : tr("agent.hiddenColumns")}</span>
          <span className="text-xs text-muted-foreground">{tr("agent.agentSeesHidden")}</span>
          {kind !== "redis" && (
            <Button type="button" size="sm" variant="ghost" className="ml-auto" disabled={suggesting} onClick={() => void suggest()}>
              {suggesting ? <Loader2 className="animate-spin" /> : <Sparkles />}
              {tr("agent.suggestName")}</Button>
          )}
        </div>
        {suggested && (
          <div className="rounded-md border border-primary/30 bg-primary/5 px-2.5 py-2">
            {suggested.length === 0 ? (
              <div className="text-xs text-muted-foreground">{tr("agent.noNamesLikePasswordToken", { columnsWord: kind === "mongodb" ? tr("agent.fields") : tr("agent.columns") })}</div>
            ) : (
              <>
                <div className="mb-1 text-xs text-muted-foreground">{tr("agent.checkedOnesHiddenUncheckedOnes")}</div>
                <div className="flex max-h-40 flex-col gap-0.5 overflow-auto">
                  {suggested.map((s, i) => (
                    <label key={i} className="flex items-center gap-2 font-mono text-[11.5px]">
                      <input
                        type="checkbox"
                        className="accent-primary"
                        checked={s.on}
                        onChange={(e) => setSuggested(suggested.map((x, j) => (j === i ? { ...x, on: e.target.checked } : x)))}
                      />
                      {sensitiveText(s.item, kind)}
                    </label>
                  ))}
                </div>
              </>
            )}
            <div className="mt-2 flex justify-end gap-1.5">
              <Button type="button" size="sm" variant="secondary" onClick={() => setSuggested(null)}>
                {tr("tabs.cancel")}</Button>
              {suggested.length > 0 && (
                <Button type="button" size="sm" onClick={() => void applySuggested()}>
                  <Check />
                  {tr("schedule.confirm")}</Button>
              )}
            </div>
          </div>
        )}
        {derived && derived.columns.length + derived.blocked.length > 0 && (
          <div className="flex flex-col gap-1 rounded-md bg-muted px-2.5 py-1.5 text-[11.5px]">
            <span className="text-muted-foreground">{tr("agent.databaseHasOtherCopiesSame")}</span>
            <div className="flex flex-wrap gap-1">
              {derived.columns.map((c, i) => (
                <span key={`c${i}`} className="rounded-md border border-border bg-background px-1.5 py-px" title={c.reason}>
                  <span className="font-mono">{sensitiveText(c.item, kind)}</span>
                  <span className="ml-1 text-muted-foreground">{c.generated ? tr("agent.computedSensitiveColumnHiddenAutomat") : tr("agent.hiddenAutomatically", { reason: c.reason })}</span>
                </span>
              ))}
              {derived.blocked.map((b, i) => (
                <span key={`b${i}`} className="rounded-md border border-border bg-background px-1.5 py-px" title={b.reason}>
                  <span className="font-mono">{b.name}</span>
                  <span className="ml-1 text-muted-foreground">{tr("agent.agentCantRead", { reason: b.reason })}</span>
                </span>
              ))}
            </div>
          </div>
        )}
        {sensitive.length > 0 ? (
          <div className="flex flex-wrap gap-1">
            {sensitive.map((s, i) => (
              <span key={i} className="flex items-center gap-1 rounded-md border border-border bg-muted px-1.5 py-px font-mono text-[11.5px]">
                {sensitiveText(s, kind)}
                <button
                  type="button"
                  className="rounded text-muted-foreground hover:text-foreground"
                  aria-label={tr("agent.stopHiding", { s: sensitiveText(s, kind) })}
                  onClick={() => void save(level, sensitive.filter((_, j) => j !== i))}
                >
                  <X className="size-3" />
                </button>
              </span>
            ))}
          </div>
        ) : (
          <span className="text-xs text-muted-foreground">{tr("agent.none")}</span>
        )}
        <div className="flex gap-1.5">
          <Input
            className="h-7 flex-1 font-mono text-[12px]"
            value={adding}
            placeholder={PLACEHOLDER[kind]}
            spellCheck={false}
            onChange={(e) => setAdding(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                void add();
              }
            }}
          />
          <Button type="button" size="sm" variant="secondary" className="h-7" disabled={!adding.trim()} onClick={() => void add()}>
            {tr("mongo.addAction")}</Button>
        </div>
        <span className="text-[11.5px] text-muted-foreground">
          {kind === "redis"
            ? tr("agent.valuesMatchingKeysArentRead")
            : kind === "mongodb"
              ? tr("agent.valuesShowHiddenSameNamed")
              : kind === "sqlite"
                ? tr("agent.databaseItselfBackstopWhenAgent")
                : tr("agent.sensitiveColumnsSameNamedColumns")}
          {kind === "postgres" && <> {tr("agent.foreignTablesMarkThemselves")}</>}
        </span>
      </div>

      <div className={section}>
        <div className="flex items-center gap-2">
          <KeyRound className="size-3.5 text-muted-foreground" />
          <span className="font-medium">{tr("agent.agentsOwnAccount")}</span>
          <span className="text-xs text-muted-foreground">{tr("agent.optionalLetDatabaseBlockToo")}</span>
        </div>
        {sensitive.length > 0 && !hasAccount && (kind === "postgres" || kind === "mysql") && (
          <div className="flex items-start gap-1.5 rounded-md bg-warning/10 px-2.5 py-1.5 text-xs text-warning">
            <AlertTriangle className="mt-px size-3.5 shrink-0" />
            <span>
              {tr("agent.agentNowUsesConnectionsOwn")}</span>
          </div>
        )}
        {partial && (
          <div className="flex items-start gap-1.5 rounded-md bg-destructive/10 px-2.5 py-1.5 text-xs text-destructive">
            <AlertTriangle className="mt-px size-3.5 shrink-0" />
            <span className="flex-1">{tr("agent.syncOnlyPartlyRanOwn")}</span>
            <Button type="button" size="sm" variant="secondary" className="h-6 shrink-0" disabled={busy} onClick={() => void syncAccount()}>
              <RefreshCw />
              {tr("agent.syncAgain")}</Button>
          </div>
        )}
        {sync && (sync.changes > 0 || sync.notes.length > 0) && (
          <div className="flex items-start gap-1.5 rounded-md bg-warning/10 px-2.5 py-1.5 text-xs text-warning">
            <AlertTriangle className="mt-px size-3.5 shrink-0" />
            <span className="flex-1">
              {sync.changes > 0 && <span className="block">{syncReason(sync)}</span>}
              {sync.notes.map((n, i) => (
                <span key={i} className="block">
                  {n}
                </span>
              ))}
            </span>
            {sync.changes > 0 && (
              <Button type="button" size="sm" variant="secondary" className="h-6 shrink-0" disabled={busy} onClick={() => void syncAccount()}>
                {busy ? <Loader2 className="animate-spin" /> : <RefreshCw />}
                {tr("agent.sync")}</Button>
            )}
          </div>
        )}
        {power && (
          <div className="flex items-start gap-1.5 rounded-md bg-warning/10 px-2.5 py-1.5 text-xs text-warning">
            <AlertTriangle className="mt-px size-3.5 shrink-0" />
            <span>{power}</span>
          </div>
        )}
        {kind === "sqlite" ? (
          <span className="text-xs text-muted-foreground">{tr("agent.sQLiteHasNoAccountsAgent")}</span>
        ) : info.access.account ? (
          <div className="flex items-center gap-2">
            <span>
              {trx("agent.using", { account: <span className="font-mono">{info.access.account}</span> })}
            </span>
            {!info.hasAccountPassword && <span className="text-xs text-destructive">{tr("agent.passwordCantFound")}</span>}
            <Button type="button" size="sm" variant="ghost" className="ml-auto" onClick={() => void clearAccount()}>
              {tr("agent.stopUsing")}</Button>
          </div>
        ) : (
          <>
            <div className="flex items-center gap-1.5">
              <Input className="h-7 w-48 font-mono text-[12px]" value={user} spellCheck={false} aria-label={tr("agent.accountName")} onChange={(e) => setUser(e.target.value)} />
              <Button type="button" size="sm" className="h-7" disabled={busy || !user.trim()} onClick={() => void createAccount()}>
                {busy && <Loader2 className="animate-spin" />}
                {tr("agent.createRead")}</Button>
              <Button type="button" size="sm" variant="ghost" className="h-7" onClick={() => setOwn(own ? null : { user: "", password: "" })}>
                {tr("agent.useExistingAccount")}</Button>
            </div>
            <span className="text-[11.5px] text-muted-foreground">
              {tr("agent.previewSQLBeforeRunsRandom", { grantsNote: kind === "postgres"
                ? tr("agent.grantsCONNECTUSAGESELECTTables")
                : kind === "mysql"
                  ? tr("agent.grantsOnlySELECTDatabaseSensitive")
                  : kind === "mongodb"
                    ? tr("agent.grantsOnlyReadRole")
                    : tr("agent.aclAllowsOnlyReadOnly") })}</span>
            {own && (
              <div className="flex items-center gap-1.5">
                <Input className="h-7 w-40 font-mono text-[12px]" placeholder={tr("agent.account")} value={own.user} onChange={(e) => setOwn({ ...own, user: e.target.value })} />
                <Input className="h-7 w-48 text-[12px]" type="password" placeholder={tr("conn.password")} value={own.password} onChange={(e) => setOwn({ ...own, password: e.target.value })} />
                <Button type="button" size="sm" className="h-7" disabled={busy || !own.user.trim() || !own.password} onClick={() => void useOwn()}>
                  {tr("agent.use")}</Button>
              </div>
            )}
          </>
        )}
      </div>
      {flash && <div className="text-xs text-success">{flash}</div>}
      {error && <div className="selectable text-xs text-destructive">{error}</div>}
    </div>
  );
}
