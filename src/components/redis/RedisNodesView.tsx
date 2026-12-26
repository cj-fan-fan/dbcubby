// 集群节点 / 主从和哨兵: the nodes of a Redis cluster or sentinel setup, in the server status
// tab. Masters first with their replicas under them; then the sentinels.
import { AlertTriangle, Loader2 } from "lucide-react";
import { useEffect, useMemo, useState } from "react";

import { api, toDbError } from "@/lib/api";
import { orderNodes, slotRanges } from "@/lib/redis";
import type { DbError, RedisMode, RedisNode } from "@/lib/types";
import { cn, formatBytes, formatCount } from "@/lib/utils";
import { tr, trx } from "@/i18n";

const ROLE: Record<string, string> = { get master() { return tr("redis.primary"); }, get replica() { return tr("redis.replica"); }, get sentinel() { return tr("conn.sentinelMode"); } };

const LINK: Record<string, { text: string; tone: "ok" | "warn" | "bad" }> = {
  connected: { get text() { return tr("redis.ok"); }, tone: "ok" },
  pfail: { get text() { return tr("redis.possiblyDown"); }, tone: "warn" },
  disconnected: { get text() { return tr("tabs.notConnected"); }, tone: "warn" },
  fail: { get text() { return tr("redis.down"); }, tone: "bad" },
  down: { get text() { return tr("redis.down"); }, tone: "bad" },
};

export function RedisNodesView({
  connId,
  mode,
  refreshKey,
  onCount,
}: {
  connId: string;
  mode: RedisMode;
  /** Reloads when this changes (the status page's refresh). */
  refreshKey: number;
  onCount: (n: number) => void;
}) {
  const [nodes, setNodes] = useState<RedisNode[] | null>(null);
  const [error, setError] = useState<DbError | null>(null);

  useEffect(() => {
    let live = true;
    api.redisNodes(connId).then(
      (list) => {
        if (!live) return;
        setNodes(list);
        setError(null);
        onCount(list.length);
      },
      (e) => live && setError(toDbError(e)),
    );
    return () => {
      live = false;
    };
  }, [connId, refreshKey, onCount]);

  const rows = useMemo(() => (nodes ? orderNodes(nodes) : []), [nodes]);
  const cluster = mode === "cluster";
  const masters = nodes?.filter((n) => n.role === "master") ?? [];
  const covered = masters.reduce((a, n) => a + n.slotCount, 0);
  const totalKeys = masters.reduce((a, n) => a + (n.keys ?? 0), 0);
  const cols = cluster
    ? "grid-cols-[64px_minmax(150px,1.2fr)_minmax(120px,1.4fr)_90px_90px_minmax(90px,0.8fr)]"
    : "grid-cols-[64px_minmax(150px,1.2fr)_90px_90px_minmax(90px,0.8fr)]";

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      {error && (
        <div className="flex items-start gap-1.5 border-b border-border bg-destructive/10 px-3 py-1.5 text-[12.5px] text-destructive">
          <AlertTriangle className="mt-px size-3.5 shrink-0" />
          <span>
            {error.message}
            {error.hint && <span className="ml-1 opacity-90">{error.hint}</span>}
          </span>
        </div>
      )}
      {nodes && (
        <div className="flex shrink-0 flex-wrap items-center gap-x-4 gap-y-1 border-b border-border px-3 py-1.5 text-[12px] text-muted-foreground">
          <span>
            {tr("redis.primariesReplicas", { mastersCount: masters.length, replicasCount: nodes.filter((n) => n.role === "replica").length, sentinels: !cluster && tr("redis.sentinels", { sentinelsCount: nodes.filter((n) => n.role === "sentinel").length }) })}
          </span>
          {cluster && (
            <span className={cn(covered < 16384 && "text-warning")}>
              {tr("redis.slotsCovered", { covered: formatCount(covered) })}{covered < 16384 ? tr("redis.someSlotsArentAssignedCluster") : ""}
            </span>
          )}
          <span>{tr("redis.keysTotal", { totalKeys: formatCount(totalKeys) })}</span>
        </div>
      )}
      <div className="min-h-0 flex-1 overflow-auto">
        <div
          className={cn(
            "sticky top-0 z-10 grid gap-x-3 border-b border-border bg-background px-3 py-1 text-[11.5px] font-medium text-muted-foreground",
            cols,
          )}
        >
          <span>{tr("users.role")}</span>
          <span>{tr("redis.address")}</span>
          {cluster && <span>{tr("redis.slots")}</span>}
          <span className="text-right">key</span>
          <span className="text-right">{tr("redis.memoryLabel")}</span>
          <span>{tr("users.status")}</span>
        </div>
        {!nodes && !error && (
          <div className="flex items-center justify-center py-8 text-[12.5px] text-muted-foreground">
            <Loader2 className="mr-2 size-3.5 animate-spin" />
            {tr("redis.readingNodes")}</div>
        )}
        {rows.map(({ node: n, child }) => {
          const link = LINK[n.link] ?? { text: n.link || tr("redis.unknown"), tone: "warn" as const };
          const unreachable = !n.reachable && n.role !== "sentinel" && !!n.error;
          const tone = unreachable && link.tone === "ok" ? "warn" : link.tone;
          return (
            <div
              key={`${n.role}${n.address}${n.id ?? ""}`}
              className={cn("grid items-center gap-x-3 border-b border-border/60 px-3 py-1.5 text-[12.5px]", cols)}
              title={[n.id ? `id ${n.id}` : null, n.flags.length ? `flags ${n.flags.join(",")}` : null, n.error, !cluster && n.role === "replica" ? tr("redis.statusSeenSentinelTakesTen") : null].filter(Boolean).join("\n") || undefined}
            >
              <span className={cn("flex items-center gap-1", child && "pl-3 text-muted-foreground")}>
                {child && <span className="text-faint-foreground">└</span>}
                <span
                  className={cn(
                    "rounded px-1.5 py-px text-[11px] font-medium",
                    n.role === "master" ? "bg-primary/12 text-primary" : n.role === "sentinel" ? "bg-muted text-muted-foreground" : "bg-muted text-foreground",
                  )}
                >
                  {ROLE[n.role] ?? n.role}
                </span>
              </span>
              <span className="flex min-w-0 items-center gap-1.5 font-mono text-[12px]">
                <span className="truncate">{n.address}</span>
                {n.current && <span className="shrink-0 rounded bg-success/15 px-1 font-sans text-[10.5px] text-success">{tr("explain.current")}</span>}
              </span>
              {cluster && (
                <span className="truncate font-mono text-[11.5px] text-muted-foreground" title={slotRanges(n.slots)}>
                  {n.role === "master" ? (n.slots.length ? tr("redis.slotsWithCount", { slots: slotRanges(n.slots), slotCount: formatCount(n.slotCount) }) : tr("redis.noSlots")) : ""}
                </span>
              )}
              <span className="text-right tabular-nums">{n.keys != null ? formatCount(n.keys) : ""}</span>
              <span className="text-right text-muted-foreground tabular-nums">{n.memory != null ? formatBytes(n.memory) : ""}</span>
              <span className="flex min-w-0 items-center gap-1.5">
                <span
                  className={cn(
                    "size-2 shrink-0 rounded-full",
                    tone === "ok" ? "bg-success" : tone === "warn" ? "bg-warning" : "bg-destructive",
                  )}
                />
                <span className="truncate">{unreachable ? tr("redis.unreachable") : link.text}</span>
              </span>
            </div>
          );
        })}
      </div>
      {cluster && (
        <div className="shrink-0 border-t border-border px-3 py-1.5 text-[11.5px] text-muted-foreground">
          {tr("redis.consolePrefixCommand")}<code className="font-mono">{tr("redis.hostPort")}</code> {trx("redis.sendSpecificNodeEG", { code: <code className="font-mono">@{masters[0]?.address ?? "10.0.0.1:7000"} INFO memory</code> })}</div>
      )}
    </div>
  );
}
