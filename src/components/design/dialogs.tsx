// Dialogs of the table designer: what the data precheck found, the statements to confirm
// before saving (dangerous ones in red; production asks for the table name), the report of
// a save that stopped halfway, and the table's DDL.
import { writeText } from "@/lib/clipboard";
import { AlertTriangle, Check, CircleAlert, CircleCheck, CircleDashed, Copy, FileCode2, Undo2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { create } from "zustand";

import { Button } from "@/components/ui/button";
import { type BackupLine, BackupLines } from "@/components/ui/confirm";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { ProdBadge } from "@/components/ui/toolbar";
import { noteClass, type CheckResult, type DesignDialect, type DesignPlan, type DesignSaved } from "@/lib/design";
import { tableLabel } from "@/lib/design";
import type { TableRef } from "@/lib/types";
import { cn, formatCount } from "@/lib/utils";
import { tr, trx } from "@/i18n";

type Pending<T, R> = (T & { resolve: (r: R) => void }) | null;

function useCopy() {
  const [copied, setCopied] = useState(false);
  const copy = (text: string) =>
    void writeText(text)
      .catch(() => navigator.clipboard?.writeText(text))
      .then(() => {
        setCopied(true);
        window.setTimeout(() => setCopied(false), 1500);
      });
  return { copied, copy };
}

// ---- Precheck ---------------------------------------------------------------------------------

interface PrecheckRequest {
  checks: CheckResult[];
  table: string;
}

const usePrecheck = create<{ current: Pending<PrecheckRequest, boolean> }>(() => ({ current: null }));

/** Shows the rows a change would reject or damage. Resolves `true` when the user goes on. */
export function showPrecheck(req: PrecheckRequest): Promise<boolean> {
  return new Promise((resolve) => {
    usePrecheck.getState().current?.resolve(false);
    usePrecheck.setState({ current: { ...req, resolve } });
  });
}

function PrecheckHost() {
  const current = usePrecheck((s) => s.current);
  const finish = (ok: boolean) => {
    current?.resolve(ok);
    usePrecheck.setState({ current: null });
  };
  if (!current) return null;
  const blocking = current.checks.some((c) => c.blocking && c.count > 0);
  return (
    <Dialog open onOpenChange={(o) => !o && finish(false)}>
      <DialogContent className="flex max-h-[82vh] max-w-[720px] flex-col" hideClose onOpenAutoFocus={(e) => e.preventDefault()}>
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <AlertTriangle className={cn("size-4", blocking ? "text-destructive" : "text-warning")} />
            {tr("design.hasDataWouldAffected", { table: current.table })}</DialogTitle>
          <DialogDescription className="text-[12.5px] leading-relaxed text-foreground/80">
            {blocking
              ? tr("design.checksRedMakeSaveFail")
              : tr("design.theseRowsWouldLoseData")}
          </DialogDescription>
        </DialogHeader>
        <div className="mx-5 mb-3 min-h-0 flex-1 space-y-2.5 overflow-auto">
          {current.checks.map((c, i) => (
            <div key={i} className={cn("rounded-md border px-3 py-2", c.blocking && c.count > 0 ? "border-destructive/40 bg-destructive/5" : "border-border")}>
              <div className="flex items-baseline gap-2 text-[12.5px]">
                <span className="font-medium">{c.subject}</span>
                {c.error ? (
                  <span className="text-muted-foreground">{tr("design.couldntCheckAdvance", { error: c.error })}</span>
                ) : (
                  <span className={cn(c.blocking ? "text-destructive" : "text-warning")}>
                    {tr("schemaDiff.rows", { count: formatCount(c.count), problem: c.problem })}
                  </span>
                )}
              </div>
              {c.samples.length > 0 && (
                <table className="selectable mt-1.5 w-full border-collapse font-mono text-[11px]">
                  <thead>
                    <tr>
                      {c.columns.map((h) => (
                        <th key={h} className="border-b border-border px-1.5 py-0.5 text-left font-sans font-medium text-muted-foreground">
                          {h}
                        </th>
                      ))}
                    </tr>
                  </thead>
                  <tbody>
                    {c.samples.map((r, j) => (
                      <tr key={j}>
                        {r.map((v, k) => (
                          <td key={k} className="max-w-[220px] truncate border-b border-border/50 px-1.5 py-0.5">
                            {v === null ? <span className="text-faint-foreground">NULL</span> : v === "" ? <span className="text-faint-foreground">{tr("grid.emptyStringInParens")}</span> : v}
                          </td>
                        ))}
                      </tr>
                    ))}
                  </tbody>
                </table>
              )}
              {c.count > c.samples.length && c.samples.length > 0 && (
                <p className="mt-1 text-[11px] text-faint-foreground">{tr("design.onlyFirstRowsListed", { samplesCount: c.samples.length })}</p>
              )}
            </div>
          ))}
        </div>
        <DialogFooter>
          <Button variant="secondary" onClick={() => finish(false)} autoFocus>
            {tr("design.goBack")}</Button>
          <Button variant={blocking ? "destructive" : "default"} onClick={() => finish(true)}>
            {blocking ? tr("conn.saveAnyway") : tr("design.continueSaving")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

// ---- Confirm ----------------------------------------------------------------------------------

interface ConfirmRequest {
  plan: DesignPlan;
  dialect: DesignDialect;
  prod: boolean;
  connName: string;
  table: TableRef;
  /** Production + dangerous: the table name must be typed. */
  typeToConfirm: string | null;
  /** 1.12.0: what is backed up first. */
  backup?: BackupLine[];
}

const useConfirmSave = create<{ current: Pending<ConfirmRequest, boolean> }>(() => ({ current: null }));

/** The statements of a save, to confirm. */
export function showDesignConfirm(req: ConfirmRequest): Promise<boolean> {
  return new Promise((resolve) => {
    useConfirmSave.getState().current?.resolve(false);
    useConfirmSave.setState({ current: { ...req, resolve } });
  });
}

/** One statement of a plan, the dangerous ones in red. */
export function StatementRow({ s, index }: { s: DesignPlan["statements"][number]; index?: number }) {
  const bookkeeping = s.role !== "ddl" && s.role !== "afterCommit" && s.role !== "rebuildRename";
  return (
    <div className={cn("flex gap-2 border-b border-border/60 px-2.5 py-1 last:border-b-0", s.danger && "bg-destructive/8")}>
      {index !== undefined && <span className="w-5 shrink-0 text-right text-faint-foreground select-none">{index}</span>}
      <div className="min-w-0 flex-1">
        <div className={cn("break-all whitespace-pre-wrap", bookkeeping && "text-muted-foreground", s.danger && "text-destructive")}>
          {s.sql.startsWith("--") ? s.sql : `${s.sql};`}
        </div>
        {(s.danger || s.note) && (
          <div className="mt-0.5 flex flex-wrap gap-1.5 font-sans text-[10.5px]">
            {s.danger && (
              <span className="inline-flex items-center gap-1 rounded-[3px] bg-destructive/15 px-1 text-destructive">
                <AlertTriangle className="size-3" />
                {s.danger}
              </span>
            )}
            {s.note && <span className="rounded-[3px] bg-muted-foreground/12 px-1 text-muted-foreground">{s.note}</span>}
          </div>
        )}
      </div>
    </div>
  );
}

/** The notes above a plan (MySQL cannot roll back, SQLite rebuilds…). */
export function PlanNotes({ plan }: { plan: DesignPlan }) {
  if (!plan.notes.length) return null;
  return (
    <div className="space-y-1">
      {plan.notes.map((n, i) => (
        <div
          key={i}
          className={cn(
            "flex gap-1.5 rounded-md px-2.5 py-1.5 text-[12px] leading-snug",
            noteClass(plan.noteKinds?.[i] ?? "info"),
          )}
        >
          <CircleAlert className="mt-px size-3.5 shrink-0 text-warning" />
          <span>{n}</span>
        </div>
      ))}
    </div>
  );
}

function ConfirmSaveHost() {
  const current = useConfirmSave((s) => s.current);
  const [typed, setTyped] = useState("");
  const { copied, copy } = useCopy();
  const cancelRef = useRef<HTMLButtonElement>(null);
  const typedRef = useRef<HTMLInputElement>(null);
  useEffect(() => {
    setTyped("");
    if (current) requestAnimationFrame(() => (current.typeToConfirm ? typedRef : cancelRef).current?.focus());
  }, [current]);
  if (!current) return null;
  const { plan, prod } = current;
  const finish = (ok: boolean) => {
    current.resolve(ok);
    useConfirmSave.setState({ current: null });
  };
  const blocked = !!current.typeToConfirm && typed !== current.typeToConfirm;
  const script = plan.statements.filter((s) => !s.sql.startsWith("--")).map((s) => `${s.sql};`).join("\n");
  const ddl = plan.statements.filter((s) => s.role === "ddl" || s.role === "afterCommit" || s.role === "rebuildRename").length;
  return (
    <Dialog open onOpenChange={(o) => !o && finish(false)}>
      <DialogContent
        className="flex max-h-[84vh] max-w-[780px] flex-col"
        hideClose
        onOpenAutoFocus={(e) => e.preventDefault()}
        onInteractOutside={(e) => e.preventDefault()}
      >
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            {plan.dangerous || prod ? <AlertTriangle className="size-4 text-destructive" /> : <FileCode2 className="size-4 text-muted-foreground" />}
            {plan.create ? tr("design.createTable") : tr("design.saveTableStructure")}
            {prod && <ProdBadge />}
          </DialogTitle>
          <DialogDescription className="text-[12.5px] leading-relaxed text-foreground/80">
            {tr("design.connnameTable", { connName: current.connName, table: tableLabel(current.table), ddl, howRun: plan.mode === "stepwise" ? tr("design.runOneTime") : plan.mode === "rebuild" ? tr("design.rebuildingWholeTableOneTransaction") : tr("design.oneTransaction") })}
          </DialogDescription>
        </DialogHeader>
        <div className="mx-5 mb-2 space-y-2">
          <PlanNotes plan={plan} />
          {current.backup && <BackupLines lines={current.backup} />}
          {plan.changes.length > 0 && (
            <ul className="flex flex-wrap gap-1 text-[11.5px]">
              {plan.changes.map((c, i) => (
                <li
                  key={i}
                  className={cn("rounded-md border px-1.5 py-px", c.danger ? "border-destructive/40 bg-destructive/8 text-destructive" : "border-border text-muted-foreground")}
                >
                  {c.text}
                </li>
              ))}
            </ul>
          )}
        </div>
        <div className="selectable mx-5 mb-3 min-h-0 flex-1 overflow-auto rounded-md border border-border bg-muted font-mono text-[11.5px] leading-[18px]">
          {plan.statements.map((s, i) => (
            <StatementRow key={i} s={s} />
          ))}
        </div>
        {current.typeToConfirm && (
          <form
            className="mx-5 mb-3 flex flex-col gap-1.5"
            onSubmit={(e) => {
              e.preventDefault();
              if (!blocked) finish(true);
            }}
          >
            <label className="text-xs text-destructive">
              {trx("design.riskyChangeProductionDatabaseType", { typeToConfirm: <span className="selectable font-mono font-medium">{current.typeToConfirm}</span> })}</label>
            <Input ref={typedRef} value={typed} spellCheck={false} autoComplete="off" className="font-mono text-xs" onChange={(e) => setTyped(e.target.value)} />
          </form>
        )}
        <DialogFooter>
          <Button variant="ghost" className="mr-auto" onClick={() => copy(script)}>
            {copied ? <Check className="text-success" /> : <Copy />}
            {copied ? tr("tabs.copied") : tr("design.copySQL")}
          </Button>
          <Button ref={cancelRef} variant="secondary" onClick={() => finish(false)}>
            {tr("tabs.cancel")}</Button>
          <Button variant={plan.dangerous || prod ? "destructive" : "default"} disabled={blocked} onClick={() => finish(true)}>
            {plan.create ? tr("design.create") : tr("common.run")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

// ---- Result of a failed save ------------------------------------------------------------------

interface ResultRequest {
  saved: DesignSaved;
  dialect: DesignDialect;
  table: string;
}

const useResult = create<{ current: Pending<ResultRequest, void> }>(() => ({ current: null }));

export function showDesignResult(req: ResultRequest): Promise<void> {
  return new Promise((resolve) => {
    useResult.getState().current?.resolve();
    useResult.setState({ current: { ...req, resolve } });
  });
}

const STATUS = {
  done: { icon: CircleCheck, get label() { return tr("users.done"); }, cls: "text-success" },
  rolledBack: { icon: Undo2, get label() { return tr("layout.rolledBack"); }, cls: "text-muted-foreground" },
  failed: { icon: AlertTriangle, get label() { return tr("users.failed"); }, cls: "text-destructive" },
  notRun: { icon: CircleDashed, get label() { return tr("conn.notRun"); }, cls: "text-faint-foreground" },
} as const;

function ResultHost() {
  const current = useResult((s) => s.current);
  const { copied, copy } = useCopy();
  if (!current) return null;
  const { outcome } = current.saved;
  const finish = () => {
    current.resolve();
    useResult.setState({ current: null });
  };
  const notRun = outcome.steps.filter((s) => s.status === "notRun" || s.status === "failed");
  const done = outcome.steps.filter((s) => s.status === "done").length;
  return (
    <Dialog open onOpenChange={(o) => !o && finish()}>
      <DialogContent className="flex max-h-[82vh] max-w-[760px] flex-col" hideClose>
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <AlertTriangle className="size-4 text-destructive" />
            {tr("design.savingDidntFinish", { table: current.table })}</DialogTitle>
          <DialogDescription className="text-[12.5px] leading-relaxed text-foreground/80">
            {outcome.rolledBack
              ? tr("design.afterErrorWholeGroupStatements")
              : done > 0
                ? tr("design.mySQLDDLCantRolledBack", { done })
                : tr("design.firstStatementFailedTableDidnt")}
          </DialogDescription>
        </DialogHeader>
        {outcome.error && (
          <div className="selectable mx-5 mb-2 rounded-md border border-destructive/40 bg-destructive/5 px-2.5 py-1.5 text-[12px]">
            <div className="text-destructive">{outcome.error.message}</div>
            {outcome.error.detail && <div className="mt-0.5 whitespace-pre-wrap text-muted-foreground">{outcome.error.detail}</div>}
            {outcome.error.hint && <div className="mt-0.5 text-muted-foreground">{outcome.error.hint}</div>}
          </div>
        )}
        <div className="selectable mx-5 mb-3 min-h-0 flex-1 overflow-auto rounded-md border border-border bg-muted font-mono text-[11.5px] leading-[18px]">
          {outcome.steps.map((s, i) => {
            const st = STATUS[s.status];
            return (
              <div key={i} className="flex gap-2 border-b border-border/60 px-2.5 py-1 last:border-b-0">
                <span className={cn("flex w-14 shrink-0 items-center gap-1 font-sans text-[10.5px]", st.cls)}>
                  <st.icon className="size-3" />
                  {st.label}
                </span>
                <span className={cn("min-w-0 break-all whitespace-pre-wrap", s.status === "notRun" && "text-muted-foreground")}>{s.sql};</span>
              </div>
            );
          })}
        </div>
        <DialogFooter>
          {notRun.length > 0 && !outcome.rolledBack && (
            <Button variant="ghost" className="mr-auto" onClick={() => copy(notRun.map((s) => `${s.sql};`).join("\n"))}>
              {copied ? <Check className="text-success" /> : <Copy />}
              {copied ? tr("tabs.copied") : tr("design.copyStatementsDidntRun")}
            </Button>
          )}
          <Button onClick={finish} autoFocus>
            {tr("common.close")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

// ---- DDL text -----------------------------------------------------------------------------------

const useDdl = create<{ current: Pending<{ title: string; text: string }, void> }>(() => ({ current: null }));

export function showDdlText(req: { title: string; text: string }): Promise<void> {
  return new Promise((resolve) => {
    useDdl.getState().current?.resolve();
    useDdl.setState({ current: { ...req, resolve } });
  });
}

function DdlHost() {
  const current = useDdl((s) => s.current);
  const { copied, copy } = useCopy();
  if (!current) return null;
  const finish = () => {
    current.resolve();
    useDdl.setState({ current: null });
  };
  return (
    <Dialog open onOpenChange={(o) => !o && finish()}>
      <DialogContent className="flex max-h-[82vh] max-w-[760px] flex-col" hideClose>
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <FileCode2 className="size-4 text-muted-foreground" />
            {current.title}
          </DialogTitle>
          <DialogDescription className="sr-only">{tr("design.tableDDL")}</DialogDescription>
        </DialogHeader>
        <pre className="selectable mx-5 mb-3 min-h-0 flex-1 overflow-auto rounded-md border border-border bg-muted px-2.5 py-2 font-mono text-[11.5px] leading-[18px] whitespace-pre-wrap">
          {current.text}
        </pre>
        <DialogFooter>
          <Button variant="ghost" className="mr-auto" onClick={() => copy(current.text)}>
            {copied ? <Check className="text-success" /> : <Copy />}
            {copied ? tr("tabs.copied") : tr("common.copy")}
          </Button>
          <Button onClick={finish} autoFocus>
            {tr("common.close")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

export default function DesignHosts() {
  return (
    <>
      <PrecheckHost />
      <ConfirmSaveHost />
      <ResultHost />
      <DdlHost />
    </>
  );
}
