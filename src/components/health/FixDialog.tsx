// "Fix with SQL…" (1.13.0): the statements the backend prepared for one finding, what they
// do in plain words, and an optional second statement (a basic policy, a GRANT back to
// signed-in users). Nothing runs here: "Run in Query Tab" opens a new query tab with the SQL
// and runs it there, through the same checks as typing it (dangerous statements, production,
// the backup before the change). On a production connection it asks first; the tab always runs
// in auto-commit (CREATE INDEX CONCURRENTLY can't run in a transaction, and a DDL must not be
// left holding its lock in an open transaction) — see lib/healthFix.ts.
import { Play } from "lucide-react";
import { useEffect, useState } from "react";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogFooter, DialogHeader } from "@/components/ui/dialog";
import { tr } from "@/i18n";
import { toDbError } from "@/lib/api";
import { type Finding, type FixPlan, healthApi, type Run } from "@/lib/health";
import { describe, effectText, primaryKeyFailure } from "@/lib/healthText";
import { confirmAction } from "@/components/ui/confirm";
import { runFix } from "@/lib/healthFix";
import { UNKNOWN_PLACE } from "@/lib/place";
import { useTabs } from "@/stores/tabs";

export function FixDialog({ finding, run, connId, prod, onClose }: { finding: Finding; run: Run; connId: string; prod: boolean; onClose: (ran: boolean) => void }) {
  const [plan, setPlan] = useState<FixPlan | null | undefined>(undefined);
  const [error, setError] = useState<string | null>(null);
  const [withOptional, setWithOptional] = useState(false);
  const d = describe(finding, { kind: run.kind });

  useEffect(() => {
    healthApi.fix(connId, finding).then(setPlan, (e) => {
      setPlan(null);
      setError(toDbError(e).message);
    });
  }, [connId, finding]);

  const optionalRuns = !!plan?.optional && !plan.optionalIsTemplate;

  const open = (execute: boolean) => {
    if (!plan) return;
    void (async () => {
      const tabs = useTabs.getState();
      const id = await runFix(
        plan,
        withOptional,
        execute,
        {
          prod,
          confirm: (statements) =>
            confirmAction({
              title: tr("health.fixConfirmTitle"),
              message: tr("health.fixConfirmMessage"),
              items: statements.map((text) => ({ text, notes: [] })),
              confirmLabel: tr("common.run"),
              tone: "prod",
            }),
          open: (sql) => tabs.newQuery({ connId, database: run.kind === "sqlite" ? null : run.database, sql, from: run.place ?? UNKNOWN_PLACE }),
          autoCommit: (tabId) => useTabs.getState().setCommitMode(tabId, "auto"),
          run: (tabId, statements) => useTabs.getState().run(tabId, statements),
        },
        () => onClose(execute),
        run.kind,
      );
      if (!id || !execute || plan.effect !== "primary_key") return;
      // A primary key that couldn't be added: a plain sentence on top, the server's text below.
      const tab = useTabs.getState().tabs.find((t) => t.id === id);
      const err = tab?.kind === "query" ? tab.error : null;
      if (!err || err.cancelled) return;
      const human = primaryKeyFailure(err, (finding.facts?.idColumn as string | undefined) ?? null);
      if (!human) return;
      useTabs.getState().patchTab(id, { error: { ...err, message: human, detail: [err.message, err.detail].filter(Boolean).join("\n") } });
    })();
  };

  return (
    <Dialog open onOpenChange={(o) => !o && onClose(false)}>
      <DialogContent className="max-w-2xl">
        <DialogHeader>
          <div className="text-[14px] font-semibold">{tr("health.fixTitle")}</div>
          <div className="text-[12.5px] text-muted-foreground">{d.title}</div>
        </DialogHeader>
        <div className="selectable max-h-[60vh] space-y-3 overflow-auto px-5 pb-4 text-[12.5px]">
          {prod && <div className="rounded-md bg-destructive/10 px-2.5 py-1.5 text-destructive">{tr("health.fixProd")}</div>}
          {plan === undefined && <div className="text-muted-foreground">{tr("health.fixLoading")}</div>}
          {plan === null && <div className="text-muted-foreground">{error ?? tr("health.fixNotAvailable")}</div>}
          {plan && (
            <>
              <p>{effectText(plan.effect)}</p>
              <pre className="overflow-auto rounded-md border border-border bg-muted/40 p-2 font-mono text-[12px] whitespace-pre-wrap">
                {plan.statements.map((s) => (s.trimEnd().endsWith(";") ? s : `${s};`)).join("\n")}
              </pre>
              {plan.optional && (
                <div className="space-y-1.5">
                  {optionalRuns ? (
                    <label className="flex items-start gap-2">
                      <input type="checkbox" className="mt-0.5" checked={withOptional} onChange={(e) => setWithOptional(e.target.checked)} />
                      <span>{plan.effect === "revoke" ? tr("health.optionalGrant") : tr("health.optionalPolicy")}</span>
                    </label>
                  ) : (
                    <div>{tr("health.optionalPolicyTemplate")}</div>
                  )}
                  <pre className="overflow-auto rounded-md border border-border bg-muted/40 p-2 font-mono text-[12px] whitespace-pre-wrap">{plan.optional}</pre>
                </div>
              )}
              <p className="text-muted-foreground">{tr("health.fixIntro")}</p>
            </>
          )}
        </div>
        <DialogFooter>
          <Button variant="ghost" onClick={() => onClose(false)}>
            {tr("common.cancel")}
          </Button>
          <Button variant="secondary" disabled={!plan} onClick={() => open(false)}>
            {tr("health.fixOpenOnly")}
          </Button>
          <Button variant={prod ? "destructive" : "default"} disabled={!plan} onClick={() => open(true)}>
            <Play />
            {tr("health.fixRun")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
