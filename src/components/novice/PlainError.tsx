// 大白话 (1.15.0): what an error means and what to do, next to the original error (which is
// always kept and copyable). Simple mode: the explanation first, the original under 「详细信息」.
// Full mode: the original first, one plain line under it (Settings › General can turn it off).
import { Check, Copy, Lightbulb, Stethoscope } from "lucide-react";
import { useState } from "react";

import { writeText } from "@/lib/clipboard";
import { classify, type PlainId } from "@/lib/plain/classify";
import type { DbError, DbKind } from "@/lib/types";
import { cn } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { plainShown, useNovice } from "@/stores/novice";
import { useTabs } from "@/stores/tabs";
import { useUi } from "@/stores/ui";
import type { TermId } from "@/i18n/glossary";
import { dynKey, tr } from "@/i18n";

import { RelatedTerms } from "./Term";

export interface Plain {
  id: PlainId;
  connId: string | null;
  kind: DbKind | null;
}

/** The explanation for `error` (from the active tab's connection unless `connId` is given). */
export function usePlain(error: (DbError & { cancelled?: boolean }) | null | undefined, connId?: string | null): Plain | null {
  const activeConn = useTabs((s) => s.tabs.find((t) => t.id === s.activeId)?.connId ?? null);
  const id = connId === undefined ? activeConn : connId;
  const kind = useConnections((s) => (id ? (s.configs.find((c) => c.id === id)?.kind ?? null) : null));
  if (!error || error.cancelled) return null;
  const p = classify(error, kind);
  return p ? { id: p, connId: id, kind } : null;
}

export const plainWhat = (id: PlainId) => tr(dynKey(`plain.${id}`) as "plain.unique");
export const plainDo = (id: PlainId) => tr(dynKey(`plain.${id}Do`) as "plain.uniqueDo");

/** Whether the explanation leads (simple mode) or follows the original (full mode). */
export function usePlainMode(): "lead" | "line" | "off" {
  return useNovice((s) => (s.mode === "simple" ? "lead" : plainShown(s) ? "line" : "off"));
}

/** The glossary words an explanation uses. */
export const PLAIN_TERMS: Partial<Record<PlainId, TermId[]>> = {
  unique: ["unique", "primaryKey"],
  uniqueDoc: ["unique", "collection"],
  foreignKey: ["foreignKey"],
  fkMissing: ["foreignKey", "primaryKey"],
  fkInUse: ["foreignKey"],
  notNull: ["notNull", "null", "defaultValue"],
  check: ["dataType"],
  badValue: ["dataType"],
  outOfRange: ["dataType"],
  // Not RLS: a missing privilege (42501, 1142) isn't a row-level policy.
  permission: ["permission"],
  auth: ["connectionString"],
  lockTimeout: ["lock", "transaction"],
  deadlock: ["lock", "transaction"],
  syntax: ["sql"],
  noTable: ["table", "migration", "schema"],
  noColumn: ["rowColumn", "table"],
  noDatabase: ["database", "connectionString"],
  readOnlyTx: ["readOnly", "transaction"],
  tooManyConnections: ["connectionPool"],
  connection: ["connectionString", "tls"],
  wrongType: ["redisKey"],
  noAuth: ["connectionString"],
  noPerm: ["permission"],
  wrongPass: ["connectionString"],
};

/** Simple mode: the explanation as a box. */
export function PlainBox({ plain, className }: { plain: Plain; className?: string }) {
  return (
    <div className={cn("rounded-md border border-border bg-background/70 p-3 text-[13px] leading-relaxed", className)} data-testid="plain-box">
      <div className="flex items-start gap-2">
        <Lightbulb className="mt-0.5 size-4 shrink-0 text-warning" />
        <div className="min-w-0">
          <p>{plainWhat(plain.id)}</p>
          <p className="mt-1 text-muted-foreground">
            <span className="font-medium text-foreground">{tr("plain.whatToDo")}</span>
            {plainDo(plain.id)}
          </p>
          <DiagnoseButton plain={plain} />
          <RelatedTerms ids={PLAIN_TERMS[plain.id] ?? []} className="mt-2" />
        </div>
      </div>
    </div>
  );
}

/** Full mode: one line under the original error. */
export function PlainLine({ plain, className }: { plain: Plain; className?: string }) {
  return (
    <div className={cn("flex items-start gap-1.5 text-xs leading-relaxed text-muted-foreground", className)} data-testid="plain-line">
      <Lightbulb className="mt-0.5 size-3.5 shrink-0 text-warning" />
      <span>
        <span className="font-medium text-foreground">{tr("plain.plainLine")}</span>
        {plainWhat(plain.id)} {plainDo(plain.id)}
        <DiagnoseButton plain={plain} inline />
      </span>
    </div>
  );
}

function DiagnoseButton({ plain, inline = false }: { plain: Plain; inline?: boolean }) {
  if ((plain.id !== "connection" && plain.id !== "connectionLost") || !plain.connId) return null;
  const connId = plain.connId;
  return (
    <button
      className={cn("flex items-center gap-1 text-xs text-primary hover:underline", inline ? "ml-1 inline-flex" : "mt-2")}
      onClick={() => {
        const status = useConnections.getState().status[connId];
        const error = status?.state === "error" ? status.error : null;
        if (error) useUi.getState().openDiagnosis(connId, error);
        else void useConnections.getState().expandConnection(connId);
      }}
    >
      <Stethoscope className="size-3" />
      {tr("plain.diagnose")}
    </button>
  );
}

/** The original error as one text block, for copying: the server's own words, labelled the way
 *  psql labels them (not translated), with the position and PostgreSQL's CONTEXT when there. */
export function rawText(e: DbError): string {
  const context = typeof e.data?.context === "string" ? e.data.context : undefined;
  return [
    e.code ? `[${e.code}] ${e.message}` : e.message,
    e.detail && `DETAIL: ${e.detail}`,
    e.hint && `HINT: ${e.hint}`,
    e.position !== undefined && e.position !== null && `POSITION: ${e.position}`,
    context && `CONTEXT: ${context}`,
  ]
    .filter(Boolean)
    .join("\n");
}

export function CopyRaw({ error }: { error: DbError }) {
  const [done, setDone] = useState(false);
  return (
    <button
      className="flex items-center gap-1 text-xs text-muted-foreground hover:text-foreground"
      onClick={() => {
        const text = rawText(error);
        void writeText(text)
          .catch(() => navigator.clipboard?.writeText(text))
          .then(() => {
            setDone(true);
            window.setTimeout(() => setDone(false), 1500);
          });
      }}
    >
      {done ? <Check className="size-3" /> : <Copy className="size-3" />}
      {done ? tr("plain.copied") : tr("plain.copyDetails")}
    </button>
  );
}
