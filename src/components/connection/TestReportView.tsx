import { Check, CircleDashed, Loader2, X } from "lucide-react";

import { DiagnosisView, useDiagnosis } from "@/components/project/DiagnosisView";
import { PlainLine, usePlainMode } from "@/components/novice/PlainError";
import { classify } from "@/lib/plain/classify";
import type { ConnectionConfig, DbError, DbKind, TestReport } from "@/lib/types";
import { cn, formatMs } from "@/lib/utils";
import { tr } from "@/i18n";

/** "Test connection" step by step: what was reached, how long it took, where it stopped. */
export function TestReportView({
  report,
  running,
  target,
  onUseSuggestion,
}: {
  report: TestReport | null;
  running: boolean;
  /** What was tested: for the plain-language explanation of a failure (1.11.0). */
  target?: { config: ConnectionConfig; password?: string | null };
  onUseSuggestion?: (host: string) => void;
}) {
  const failed = !running && report && !report.ok ? report.error : null;
  const { diagnosis } = useDiagnosis(target ? failed : null, target ?? {});
  if (running && !report) {
    return (
      <div className="flex items-center gap-1.5 rounded-md bg-muted px-2.5 py-2 text-xs text-muted-foreground">
        <Loader2 className="size-3.5 animate-spin" />
        {tr("conn.testingConnection")}</div>
    );
  }
  if (!report) return null;
  const err = report.error;
  return (
    <div
      className={cn(
        "selectable rounded-md border px-2.5 py-2 text-xs",
        report.ok ? "border-success/30 bg-success/[0.06]" : "border-destructive/30 bg-destructive/[0.05]",
      )}
    >
      <ol className="flex flex-col gap-1">
        {report.stages.map((s, i) => (
          <li key={i} className="flex items-start gap-2">
            <span className="mt-px flex size-3.5 shrink-0 items-center justify-center">
              {s.status === "ok" ? (
                <Check className="size-3.5 text-success" />
              ) : s.status === "failed" ? (
                <X className="size-3.5 text-destructive" strokeWidth={2.5} />
              ) : (
                <CircleDashed className="size-3 text-faint-foreground" />
              )}
            </span>
            <span
              className={cn(
                "min-w-0 flex-1",
                s.status === "skipped" && "text-faint-foreground",
                s.status === "failed" && "font-medium text-destructive",
              )}
            >
              {s.label}
              {s.status === "ok" && s.detail && <span className="text-muted-foreground"> · {s.detail}</span>}
            </span>
            <span className="shrink-0 text-muted-foreground tabular-nums">
              {s.status === "skipped" ? tr("conn.notRun") : s.elapsedMs != null ? formatMs(s.elapsedMs) : ""}
            </span>
          </li>
        ))}
      </ol>
      <div className={cn("mt-1.5 border-t pt-1.5", report.ok ? "border-success/20" : "border-destructive/20")}>
        {report.ok ? (
          <span className="font-medium text-success">
            {tr("conn.connectedTotal", { serverVersion: report.serverVersion, elapsedMs: formatMs(report.elapsedMs) })}
          </span>
        ) : diagnosis ? (
          <DiagnosisView d={diagnosis} onUseSuggestion={onUseSuggestion} />
        ) : err ? (
          <div className="flex flex-col gap-0.5">
            <span className="font-medium text-destructive">{err.message}</span>
            {err.detail && <span className="break-words text-muted-foreground">{err.detail}</span>}
            {err.hint && <span className="text-foreground/80">{err.hint}</span>}
            <TestPlain error={err} kind={target?.config.kind ?? null} />
          </div>
        ) : null}
      </div>
    </div>
  );
}

/** 大白话 (1.15.0) for a failure the diagnosis doesn't cover (a wrong password, a missing database…). */
function TestPlain({ error, kind }: { error: DbError; kind: DbKind | null }) {
  const mode = usePlainMode();
  const id = classify(error, kind);
  // A bare "couldn't connect" adds nothing to the steps above.
  if (!id || id === "connection" || mode === "off") return null;
  return <PlainLine plain={{ id, connId: null, kind }} className="mt-1" />;
}
