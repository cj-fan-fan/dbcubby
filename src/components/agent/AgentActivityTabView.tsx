// Agent 活动: every call AI agents made (time, client, connection, tool, statement with
// passwords hidden, outcome, rows, time, the owner's answer to writes), with filters; a
// statement goes to an editor tab in one click. Kept 30 days / 10,000 entries. Loaded the first
// time the tab opens (⌥⌘K, ⌘K, 工具 › Agent 活动…).
import { writeText } from "@/lib/clipboard";
import { ArchiveRestore, Bot, Check, ChevronDown, ChevronRight, Copy, Loader2, SquarePen, Trash2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";

import { DbIcon } from "@/components/connection/DbIcon";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { type Activity, agentApi, type Outcome } from "@/lib/agent";
import { decisionLabel, editorTarget, outcomeLabel, shownStatement, toolLabel } from "@/lib/agentText";
import { isNotKept, shownKept } from "@/lib/notKept";
import { toDbError } from "@/lib/api";
import { cn, formatCount } from "@/lib/utils";
import { useAgent } from "@/stores/agent";
import { useConnections } from "@/stores/connections";
import { type AgentActivityTab, useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import { locale, tr } from "@/i18n";

const PAGE = 200;

const selectClass = "h-6 rounded-md border border-input-border bg-input px-1.5 text-[12px] outline-none focus-visible:ring-2 focus-visible:ring-ring/40";

function time(at: number): string {
  const d = new Date(at);
  const today = new Date();
  const hms = d.toLocaleTimeString(locale(), { hour12: false });
  return d.toDateString() === today.toDateString() ? hms : `${d.getMonth() + 1}-${String(d.getDate()).padStart(2, "0")} ${hms}`;
}

export default function AgentActivityTabView({ tab, active }: { tab: AgentActivityTab; active: boolean }) {
  const version = useAgent((s) => s.version);
  const status = useAgent((s) => s.status);
  const configs = useConnections((s) => s.configs);
  const patchTab = useTabs((s) => s.patchTab);
  const [connId, setConnId] = useState("");
  const [client, setClient] = useState("");
  const [outcome, setOutcome] = useState<Outcome | "">("");
  const [clients, setClients] = useState<string[]>([]);
  const [rows, setRows] = useState<Activity[] | null>(null);
  const [more, setMore] = useState(false);
  const [loading, setLoading] = useState(false);
  const [open, setOpen] = useState<number | null>(null);
  const [copied, setCopied] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);

  const query = useCallback(
    (beforeId: number | null) => agentApi.activity({ connId: connId || null, client: client || null, outcome: outcome || null, beforeId, limit: PAGE }),
    [connId, client, outcome],
  );

  // The first page, again on every new call while the tab is shown.
  useEffect(() => {
    if (!active) return;
    let live = true;
    setLoading(true);
    query(null).then(
      (r) => {
        if (!live) return;
        setRows(r);
        setMore(r.length === PAGE);
        setError(null);
      },
      (e) => live && setError(toDbError(e).message),
    ).finally(() => live && setLoading(false));
    void agentApi.activityClients().then((c) => live && setClients(c), () => {});
    return () => {
      live = false;
    };
  }, [query, version, active]);

  useEffect(() => {
    if (rows) patchTab(tab.id, { status: { text: tr("agent.records", { rowsCount: `${formatCount(rows.length)}${more ? "+" : ""}` }), tone: "muted" } });
  }, [rows, more, tab.id, patchTab]);

  const loadMore = async () => {
    if (!rows?.length) return;
    setLoading(true);
    try {
      const r = await query(rows[rows.length - 1].id);
      setRows([...rows, ...r]);
      setMore(r.length === PAGE);
    } catch (e) {
      setError(toDbError(e).message);
    } finally {
      setLoading(false);
    }
  };

  const clear = async () => {
    const ok = await confirmAction({ title: tr("agent.clearAgentActivity"), message: tr("agent.deleteAllCallRecordsDoesnt"), confirmLabel: tr("settings.clear"), tone: "danger" });
    if (!ok) return;
    try {
      await agentApi.activityClear();
      setRows([]);
      setMore(false);
    } catch (e) {
      setError(toDbError(e).message);
    }
  };

  const toEditor = (a: Activity) => {
    const text = shownStatement(a);
    if (!text || !a.connId || !configs.some((c) => c.id === a.connId)) return;
    const target = editorTarget(a.kind);
    if (target === "redis") {
      // The Redis console takes one line at a time: the command goes to the clipboard.
      void writeText(text);
      useTabs.getState().newQuery({ connId: a.connId, database: a.database });
      return;
    }
    useTabs.getState().newQuery({ connId: a.connId, database: a.database, sql: text });
  };

  const copy = (a: Activity) => {
    const text = shownStatement(a);
    if (!text) return;
    void writeText(text).then(() => {
      setCopied(a.id);
      window.setTimeout(() => setCopied((c) => (c === a.id ? null : c)), 1200);
    });
  };

  return (
    <div className={cn("flex h-full min-h-0 flex-col bg-background", !active && "hidden")}>
      <div className="flex h-9 shrink-0 items-center gap-2 border-b border-border px-3">
        <Bot className="size-4 text-muted-foreground" />
        <span className="text-[13px] font-medium">{tr("layout.agentActivity")}</span>
        <span className="truncate text-xs text-muted-foreground">
          {tr("agent.pausedKept", { state: status?.enabled ? (status.paused ? tr("agent.paused") : tr("agent.agentsConnected", { clientsCount: status.clients.length })) : tr("agent.aiAgentAccessOff") })}</span>
        <div className="ml-auto flex items-center gap-1.5">
          <select className={selectClass} value={connId} onChange={(e) => setConnId(e.target.value)} aria-label={tr("agent.filterConnection")}>
            <option value="">{tr("agent.allConnections")}</option>
            {configs.map((c) => (
              <option key={c.id} value={c.id}>
                {c.name}
              </option>
            ))}
          </select>
          <select className={selectClass} value={client} onChange={(e) => setClient(e.target.value)} aria-label={tr("agent.filterClient")}>
            <option value="">{tr("agent.allClients")}</option>
            {clients.map((c) => (
              <option key={c} value={c}>
                {c}
              </option>
            ))}
          </select>
          <select className={selectClass} value={outcome} onChange={(e) => setOutcome(e.target.value as Outcome | "")} aria-label={tr("agent.filterResult")}>
            <option value="">{tr("agent.allResults")}</option>
            {(["ok", "denied", "error", "timeout"] as const).map((o) => (
              <option key={o} value={o}>
                {outcomeLabel(o)}
              </option>
            ))}
          </select>
          <Button variant="ghost" size="sm" onClick={() => useUi.getState().openSettings("agent")}>
            {tr("palette.settings")}</Button>
          <Button variant="ghost" size="icon-sm" title={tr("agent.clearRecords")} aria-label={tr("agent.clearRecords")} onClick={() => void clear()} disabled={!rows?.length}>
            <Trash2 />
          </Button>
        </div>
      </div>
      {error && <div className="selectable shrink-0 border-b border-border bg-destructive/10 px-3 py-1.5 text-[12.5px] text-destructive">{error}</div>}
      {rows && rows.length === 0 ? (
        <div className="flex flex-1 flex-col items-center justify-center gap-2 px-8 text-center text-muted-foreground">
          <Bot className="size-8 opacity-60" />
          <div className="text-[14px] font-medium text-foreground">{tr("agent.noCallsRecordedYet")}</div>
          <div className="text-[12.5px]">{tr("agent.afterTurnAgentAccessSettings")}</div>
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-auto">
          <table className="w-full table-fixed border-collapse text-[12px]">
            <thead className="sticky top-0 z-[1] bg-background text-left text-[11px] text-muted-foreground">
              <tr className="border-b border-border">
                <th className="w-6" />
                <th className="w-[118px] px-2 py-1 font-normal">{tr("status.time")}</th>
                <th className="w-[110px] px-2 py-1 font-normal">{tr("status.client")}</th>
                <th className="w-[140px] px-2 py-1 font-normal">{tr("common.connection")}</th>
                <th className="w-[92px] px-2 py-1 font-normal">{tr("agent.tool")}</th>
                <th className="px-2 py-1 font-normal">{tr("tabs.statement")}</th>
                <th className="w-[70px] px-2 py-1 font-normal">{tr("agent.result")}</th>
                <th className="w-[64px] px-2 py-1 text-right font-normal">{tr("explain.rowsHeader")}</th>
                <th className="w-[70px] px-2 py-1 text-right font-normal">{tr("status.duration")}</th>
                <th className="w-[78px] px-2 py-1 font-normal">{tr("agent.approval")}</th>
              </tr>
            </thead>
            <tbody>
              {rows?.map((a) => {
                const expanded = open === a.id;
                const stmt = shownStatement(a);
                return [
                  <tr
                    key={a.id}
                    className={cn("cursor-default border-b border-border/50 hover:bg-hover", expanded && "bg-hover")}
                    onClick={() => setOpen(expanded ? null : a.id)}
                  >
                    <td className="pl-2 text-muted-foreground">{expanded ? <ChevronDown className="size-3" /> : <ChevronRight className="size-3" />}</td>
                    <td className="px-2 py-1 text-muted-foreground tabular-nums">{time(a.at)}</td>
                    <td className="truncate px-2 py-1">{a.client}</td>
                    <td className="truncate px-2 py-1">
                      <span className="flex min-w-0 items-center gap-1">
                        {a.kind && <DbIcon kind={a.kind} className="size-3.5 shrink-0" />}
                        <span className="truncate">{a.connName ?? "—"}</span>
                      </span>
                    </td>
                    <td className="truncate px-2 py-1">{toolLabel(a.tool)}</td>
                    <td className="truncate px-2 py-1 font-mono text-[11.5px] text-muted-foreground">{shownKept(stmt) ?? ""}</td>
                    <td
                      className={cn(
                        "px-2 py-1",
                        a.outcome === "ok" ? "text-success" : a.outcome === "denied" ? "text-warning" : "text-destructive",
                      )}
                    >
                      {outcomeLabel(a.outcome)}
                    </td>
                    <td className="px-2 py-1 text-right tabular-nums">{a.rows !== null ? formatCount(a.rows) : ""}</td>
                    <td className="px-2 py-1 text-right text-muted-foreground tabular-nums">{a.elapsedMs < 1000 ? `${a.elapsedMs.toFixed(a.elapsedMs < 10 ? 1 : 0)} ms` : `${(a.elapsedMs / 1000).toFixed(1)} s`}</td>
                    <td className="truncate px-2 py-1">{a.decision ? decisionLabel(a.decision) : ""}</td>
                  </tr>,
                  expanded && (
                    <tr key={`${a.id}-d`} className="border-b border-border/50 bg-muted/40">
                      <td />
                      <td colSpan={9} className="px-2 py-2">
                        <div className="flex flex-col gap-1.5">
                          {a.decision === "edited" && a.statement && (
                            <div>
                              <div className="text-[11px] text-muted-foreground">{tr("agent.agentsOriginalStatement")}</div>
                              <pre className="selectable font-mono text-[11.5px] whitespace-pre-wrap break-all text-muted-foreground line-through decoration-muted-foreground/50">{shownKept(a.statement)}</pre>
                            </div>
                          )}
                          {stmt && (
                            <div>
                              {a.decision === "edited" && <div className="text-[11px] text-muted-foreground">{tr("agent.statementRunAfterEditing")}</div>}
                              <pre className="selectable font-mono text-[11.5px] whitespace-pre-wrap break-all">{shownKept(stmt)}</pre>
                            </div>
                          )}
                          {a.message && <div className="selectable text-[12px] text-muted-foreground">{shownKept(a.shown ?? a.message)}</div>}
                          {a.message && a.shown && (
                            <div>
                              <div className="text-[11px] text-muted-foreground">{tr("agent.sentToAgent")}</div>
                              <div className="selectable text-[12px] text-muted-foreground/80">{shownKept(a.message)}</div>
                            </div>
                          )}
                          {a.backupId && a.connId && (
                            <button
                              type="button"
                              className="flex w-fit items-center gap-1 text-[12px] text-primary hover:underline"
                              onClick={(e) => {
                                e.stopPropagation();
                                useTabs.getState().openBackup(a.connId!, null, { entryId: a.backupId ?? null, table: null });
                              }}
                            >
                              <ArchiveRestore className="size-3.5" />
                              {tr("backup.activityBackup")}
                            </button>
                          )}
                          <div className="text-[11px] text-muted-foreground">
                            {[a.database ? tr("agent.database", { database: a.database }) : "", tr("agent.toolTool", { tool: a.tool }), new Date(a.at).toLocaleString(locale(), { hour12: false })].filter(Boolean).join(" · ")}
                          </div>
                          {/* Not kept (a password): nothing to copy or open (1.17.0). */}
                          {stmt && !isNotKept(stmt) && (
                            <div className="flex gap-1.5">
                              <Button size="sm" variant="secondary" onClick={(e) => (e.stopPropagation(), copy(a))}>
                                {copied === a.id ? <Check className="text-success" /> : <Copy />}
                                {copied === a.id ? tr("tabs.copied") : tr("agent.copyStatement")}
                              </Button>
                              <Button
                                size="sm"
                                variant="secondary"
                                disabled={!a.connId || !configs.some((c) => c.id === a.connId)}
                                title={a.kind === "redis" ? tr("agent.opensRedisConsoleCommandCopied") : tr("agent.openNewQueryTab")}
                                onClick={(e) => (e.stopPropagation(), toEditor(a))}
                              >
                                <SquarePen />
                                {tr("agent.openEditor")}</Button>
                            </div>
                          )}
                        </div>
                      </td>
                    </tr>
                  ),
                ];
              })}
            </tbody>
          </table>
          {(more || loading) && (
            <div className="flex justify-center py-2">
              <Button size="sm" variant="ghost" disabled={loading} onClick={() => void loadMore()}>
                {loading && <Loader2 className="animate-spin" />}
                {loading ? tr("agent.loading") : tr("agent.earlierRecords")}
              </Button>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
