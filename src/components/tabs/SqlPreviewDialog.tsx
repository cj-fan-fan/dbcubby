import { writeText } from "@/lib/clipboard";
import { AlertTriangle, Check, Copy, FileCode2, Lightbulb } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { create } from "zustand";

import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { ProdBadge } from "@/components/ui/toolbar";
import { HOLD_DIALOG_MS, useClickHold } from "@/hooks/useClickHold";
import { RelatedTerms } from "@/components/novice/Term";
import type { TermId } from "@/i18n/glossary";
import type { PreviewStatement, TableRef } from "@/lib/types";
import { cn } from "@/lib/utils";
import { confirmSummaryShown, useNovice } from "@/stores/novice";
import { joinSentences, tr } from "@/i18n";
import { BackupLines, type BackupLine } from "@/components/ui/confirm";

export interface SqlPreviewRequest {
  statements: PreviewStatement[];
  /** The table, or the tables of a query result. */
  table: TableRef | TableRef[];
  connName: string;
  prod: boolean;
  /** Manual commit: saving leaves the transaction open. */
  manual: boolean;
  /** Label of the button that saves; absent = only looking. */
  confirm?: string;
  /** MongoDB commands (run one by one, no transaction) instead of SQL. */
  mongo?: boolean;
  /** What is risky about the save (deleting documents, removing fields), shown in red. */
  risk?: string | null;
  /** MongoDB: what is backed up first goes into `asks` too (「改之前会先备份这 N 份文档」).
   *  1.15.0: rows foreign keys delete or change with these (`along`), and why the backup will
   *  be asked about (`asks`); from `planSave`. */
  backup?: { along: string[]; asks: BackupLine[] };
}

const usePreview = create<{ current: (SqlPreviewRequest & { resolve: (ok: boolean) => void }) | null }>(() => ({
  current: null,
}));

/** Shows the statements a save runs. With `confirm`, resolves `true` when the user goes ahead. */
export function showSqlPreview(req: SqlPreviewRequest): Promise<boolean> {
  return new Promise((resolve) => {
    usePreview.getState().current?.resolve(false);
    usePreview.setState({ current: { ...req, resolve } });
  });
}

/** The statements as one script (what 复制 puts on the clipboard). */
export function previewScript(statements: PreviewStatement[], mongo = false): string {
  return statements.map((s) => (mongo ? s.sql : `${s.sql};`)).join("\n");
}

/**
 * 大白话 (1.15.0): the line at the top of a save's preview — what changes where, and that it
 * is production ("会在 r115_order 里改 1 行。这是生产库……"). Every statement of a save changes
 * exactly one row / document, so counting statements counts rows. Only added: the statements,
 * title and buttons below are unchanged.
 */
export function previewSummary(req: Pick<SqlPreviewRequest, "statements" | "table" | "prod" | "manual" | "mongo" | "backup">): string | null {
  const n = { update: 0, insert: 0, delete: 0 };
  for (const st of req.statements) n[st.op] += 1;
  const doc = !!req.mongo;
  const parts = [
    n.update && tr(doc ? "plain.previewUpdateDoc" : "plain.previewUpdate", { n: n.update }),
    n.insert && tr(doc ? "plain.previewInsertDoc" : "plain.previewInsert", { n: n.insert }),
    n.delete && tr(doc ? "plain.previewDeleteDoc" : "plain.previewDelete", { n: n.delete }),
  ].filter((p): p is string => !!p);
  if (parts.length === 0) return null;
  const one = (t: TableRef) => t.name;
  const table = Array.isArray(req.table) ? req.table.map(one).join(tr("tabs.listSep")) : one(req.table);
  const out = [tr("plain.previewSummary", { table, parts: parts.join(tr("tabs.listSep")) })];
  for (const a of req.backup?.along ?? []) out.push(tr("plain.sentence", { text: a }));
  // Manual commit on production: one sentence, "right away" isn't true before the commit.
  const open = req.manual && !req.mongo;
  if (req.prod) out.push(tr(open ? "plain.previewProdManual" : "plain.confirmProd"));
  else if (open) out.push(tr("plain.previewManual"));
  return joinSentences(out);
}

const OP_LABEL = { get update() { return tr("tabs.edit"); }, get insert() { return tr("tabs.add"); }, get delete() { return tr("tabs.delete"); } } as const;

export function SqlPreviewHost() {
  const current = usePreview((s) => s.current);
  const summaryOn = useNovice(confirmSummaryShown);
  const summary = current && summaryOn ? previewSummary(current) : null;
  const [copied, setCopied] = useState(false);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const okRef = useRef<HTMLButtonElement>(null);
  const finish = (ok: boolean) => {
    current?.resolve(ok);
    usePreview.setState({ current: null });
  };
  // It can follow a question at once (save the unsaved changes?), its button where that one's was.
  const okHold = useClickHold(current, HOLD_DIALOG_MS);

  useEffect(() => {
    setCopied(false);
    if (current) requestAnimationFrame(() => (current.prod || !current.confirm ? cancelRef : okRef).current?.focus());
  }, [current]);

  if (!current) return <Dialog open={false} />;
  const { statements, prod, manual, confirm, table, mongo, risk } = current;
  const one = (t: TableRef) => (t.schema ? `${t.schema}.${t.name}` : t.name);
  const name = Array.isArray(table) ? table.map(one).join(tr("tabs.listSep")) : one(table);
  const copy = () => {
    const text = previewScript(statements, mongo);
    void writeText(text)
      .catch(() => navigator.clipboard?.writeText(text))
      .then(() => setCopied(true));
  };

  return (
    <Dialog open onOpenChange={(o) => !o && finish(false)}>
      <DialogContent
        className="flex max-h-[80vh] max-w-[760px] flex-col"
        hideClose
        onOpenAutoFocus={(e) => e.preventDefault()}
        onInteractOutside={(e) => confirm && e.preventDefault()}
      >
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            {prod && confirm ? <AlertTriangle className="size-4 text-destructive" /> : <FileCode2 className="size-4 text-muted-foreground" />}
            {confirm ? (prod ? tr("tabs.saveChangesProductionDatabase") : mongo ? tr("tabs.confirmCommandsRun") : tr("tabs.confirmStatementsRun")) : mongo ? tr("tabs.previewCommands") : tr("palette.previewSQL")}
            {prod && <ProdBadge />}
          </DialogTitle>
          {summary && (
            <div className="mt-1 flex items-start gap-1.5 rounded-md bg-muted px-2.5 py-1.5 text-[12.5px] leading-relaxed" data-testid="preview-summary">
              <Lightbulb className="mt-0.5 size-3.5 shrink-0 text-warning" />
              <span className="min-w-0">
                {summary}
                {prod && <RelatedTerms ids={["production"] satisfies TermId[]} className="mt-1" />}
              </span>
            </div>
          )}
          {current.backup && (
            <BackupLines
              className="mt-1"
              lines={[...(summary ? [] : current.backup.along.map((text) => ({ text, tone: "warn" as const }))), ...current.backup.asks]}
            />
          )}
          <DialogDescription className="text-[12.5px] leading-relaxed text-foreground/80">
            {mongo ? (
              <>
                {tr("tabs.commandsRunOneOneMongoDB", { connName: current.connName, name, statementsCount: statements.length })}</>
            ) : (
              <>
                {tr("tabs.statementsRunOneTransactionEvery", { connName: current.connName, name, statementsCount: statements.length, openNote: manual
                  ? tr("tabs.transactionStaysOpenAfterwardsTakes")
                  : tr("tabs.commitsOnlyIfAllSucceed") })}</>
            )}
            {risk && (
              <span className="mt-1 flex items-center gap-1 font-medium text-destructive">
                <AlertTriangle className="size-3.5 shrink-0" />
                {risk}
              </span>
            )}
          </DialogDescription>
        </DialogHeader>
        <div className="selectable mx-5 mb-1 min-h-0 flex-1 overflow-auto rounded-md border border-border bg-muted font-mono text-[11.5px] leading-[18px]">
          {statements.map((s, i) => (
            <div key={i} className="flex gap-2 border-b border-border/60 px-2.5 py-1 last:border-b-0">
              <span
                className={cn(
                  "mt-px h-4 shrink-0 rounded-[3px] px-1 font-sans text-[10px] leading-4 font-semibold select-none",
                  s.op === "delete"
                    ? "bg-destructive/15 text-destructive"
                    : s.op === "insert"
                      ? "bg-success/15 text-success"
                      : "bg-warning/15 text-warning",
                )}
              >
                {OP_LABEL[s.op]}
              </span>
              <span className="min-w-0 break-all whitespace-pre-wrap">
                {s.sql}
                {mongo ? "" : ";"}
              </span>
            </div>
          ))}
        </div>
        <p className="mx-5 mb-3 text-[11px] text-faint-foreground">
          {mongo
            ? tr("tabs.sameCommandsRunMongoShell")
            : tr("tabs.valuesFilledReadingRealRun")}
        </p>
        <DialogFooter>
          <Button variant="ghost" className="mr-auto" onClick={copy}>
            {copied ? <Check className="text-success" /> : <Copy />}
            {copied ? tr("tabs.copied") : tr("tabs.copyAll")}
          </Button>
          <Button ref={cancelRef} variant="secondary" onClick={() => finish(false)}>
            {confirm ? tr("tabs.cancel") : tr("common.close")}
          </Button>
          {confirm && (
            <Button ref={okRef} variant={prod ? "destructive" : "default"} hold={okHold} onClick={() => finish(true)}>
              {confirm}
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
