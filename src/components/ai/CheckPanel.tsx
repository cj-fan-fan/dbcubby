// 核对 (1.9.0): rule checks of the editor's SQL, no AI and no AI source needed. Each finding has
// a level (提示 / 注意 / 危险); clicking one selects where it is. Loaded on first use.
import { AlertOctagon, AlertTriangle, Info, ListChecks, Loader2, RefreshCw, X } from "lucide-react";
import { useCallback, useEffect, useState } from "react";

import { Button } from "@/components/ui/button";
import { aiApi } from "@/lib/ai";
import { dialectOf } from "@/lib/sql";
import { type Finding, LEVEL_LABELS, lintStatements, sqlNames } from "@/lib/sqlLint";
import type { DbKind } from "@/lib/types";
import { cn } from "@/lib/utils";
import { useAiUi } from "@/stores/ai";
import { plainShown, useNovice } from "@/stores/novice";
import { dynKey, tr } from "@/i18n";

const COUNT_KEYS = { danger: "ai.countDanger", warn: "ai.countWarn", info: "ai.countInfo" } as const;

interface Props {
  tabId: string;
  connId: string;
  database: string | null;
  kind: DbKind;
  nonce: number;
  editor: () => { statements: () => { sql: string; from: number }[]; select: (from: number, to: number) => void } | null;
}

export function CheckPanel({ tabId, connId, database, kind, nonce, editor }: Props) {
  // 大白话 (1.15.0): one plain line per finding, by its rule.
  const plainOn = useNovice(plainShown);
  const [findings, setFindings] = useState<Finding[] | null>(null);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState<string | null>(null);
  const [expanded, setExpanded] = useState<number | null>(null);

  const check = useCallback(
    async (refresh = false) => {
      const ed = editor();
      if (!ed) return;
      setBusy(true);
      setNote(null);
      let schema = null;
      if (database) {
        try {
          const text = ed
            .statements()
            .map((st) => st.sql)
            .join("\n");
          schema = await aiApi.lintSchema(connId, database, sqlNames(text, dialectOf(kind)), refresh);
        } catch (e) {
          setNote(tr("ai.couldntReadTableStructureSo", { message: (e as { message?: string }).message ?? String(e) }));
        }
      } else {
        setNote(tr("ai.noDatabaseSelectedOnlyChecks"));
      }
      const prefs = await aiApi.prefs().catch(() => null);
      const found = lintStatements(ed.statements(), {
        dialect: dialectOf(kind),
        tables: schema?.schema.tables ?? [],
        links: schema?.schema.links ?? [],
        sqlMode: schema?.sqlMode ?? null,
        bigTableRows: prefs?.prefs.bigTableRows ?? 100_000,
      });
      setFindings(found);
      setExpanded(null);
      setBusy(false);
    },
    [connId, database, editor, kind],
  );

  useEffect(() => {
    void check();
    // On every request to check (and when the database changes).
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [nonce, database]);

  const icon = (f: Finding) =>
    f.level === "danger" ? (
      <AlertOctagon className="size-3.5 shrink-0 text-destructive" />
    ) : f.level === "warn" ? (
      <AlertTriangle className="size-3.5 shrink-0 text-warning" />
    ) : (
      <Info className="size-3.5 shrink-0 text-muted-foreground" />
    );

  return (
    <div className="flex max-h-[45%] min-h-[64px] shrink-0 flex-col border-t border-border bg-background text-xs" data-check-panel>
      <div className="flex h-7 shrink-0 items-center gap-1.5 border-b border-border px-2">
        <ListChecks className="size-3.5 text-primary" />
        <span className="font-medium">{tr("tabs.check")}</span>
        <span className="text-muted-foreground">
          {busy
            ? tr("ai.checking")
            : findings
              ? findings.length === 0
                ? tr("ai.noProblemsFound")
                : tr("ai.findingsList", { findingsCount: findings.length, list: (["danger", "warn", "info"] as const)
                    .map((l) => {
                      const n = findings.filter((f) => f.level === l).length;
                      return n ? tr(COUNT_KEYS[l], { n }) : "";
                    })
                    .filter(Boolean)
                    .join(tr("common.listSep")) })
              : ""}
        </span>
        <span className="text-faint-foreground">{tr("ai.ruleBasedNoAI")}</span>
        <Button size="sm" variant="ghost" className="ml-auto h-5 px-1.5 text-xs" onClick={() => void check(true)} disabled={busy} title={tr("ai.reloadTableStructureCheckAgain")}>
          {busy ? <Loader2 className="animate-spin" /> : <RefreshCw />}
          {tr("ai.checkAgain")}</Button>
        <Button size="sm" variant="ghost" className="h-5 w-5 p-0" onClick={() => useAiUi.getState().closeCheck(tabId)} title={tr("common.close")}>
          <X />
        </Button>
      </div>
      {note && <div className="shrink-0 px-2 py-1 text-faint-foreground">{note}</div>}
      <div className="min-h-0 flex-1 overflow-auto py-0.5">
        {findings?.map((f, i) => (
          <div key={`${f.rule}:${f.from}:${i}`}>
            <button
              className={cn("flex w-full items-start gap-1.5 px-2 py-1 text-left hover:bg-hover", expanded === i && "bg-active")}
              onClick={() => {
                editor()?.select(f.from, f.to);
                setExpanded(expanded === i ? null : i);
              }}
              title={tr("ai.clickJumpSpotStatement")}
            >
              {icon(f)}
              <span
                className={cn(
                  "shrink-0 rounded px-1 text-[10.5px]",
                  f.level === "danger" ? "bg-destructive/10 text-destructive" : f.level === "warn" ? "bg-warning/15 text-warning" : "bg-muted text-muted-foreground",
                )}
              >
                {LEVEL_LABELS[f.level]}
              </span>
              <span className="min-w-0 flex-1">{f.message}</span>
            </button>
            {plainOn && (
              <p className="px-2 pb-1 pl-[42px] text-[11.5px] leading-relaxed text-muted-foreground" data-testid="lint-plain">
                {tr(dynKey(`plain.lint_${f.rule}`) as "plain.lint_no_where")} {tr(dynKey(`plain.lint_${f.rule}Do`) as "plain.lint_no_whereDo")}
              </p>
            )}
            {expanded === i && f.detail && <p className="selectable px-2 pb-1.5 pl-[42px] leading-relaxed text-muted-foreground">{f.detail}</p>}
          </div>
        ))}
      </div>
    </div>
  );
}
