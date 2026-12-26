// The database's own output (copy, save to a file), the plan as indented text, the statement
// that was sent, SQLite's bytecode and the tabular EXPLAIN of old MySQL servers.
import { Copy, Save } from "lucide-react";
import { useState } from "react";

import { Button } from "@/components/ui/button";
import { type Plan, type PlanTable, planOutline, planTableText } from "@/lib/explain";
import { cn } from "@/lib/utils";
import { tr } from "@/i18n";

type Part = "raw" | "outline" | "sent" | "bytecode" | "table";

export function RawView({
  plan,
  onCopy,
  onSave,
}: {
  plan: Plan;
  onCopy: (text: string) => Promise<void>;
  onSave: () => Promise<string | null>;
}) {
  const parts: { id: Part; label: string }[] = [
    { id: "raw", label: tr("explain.databaseOutput") },
    ...(plan.nodes.length > 0 ? [{ id: "outline" as const, label: tr("explain.textOutline") }] : []),
    ...(plan.table ? [{ id: "table" as const, label: tr("explain.table") }] : []),
    ...(plan.bytecode ? [{ id: "bytecode" as const, label: tr("explain.bytecode") }] : []),
    { id: "sent", label: tr("explain.statementSent") },
  ];
  const [part, setPart] = useState<Part>("raw");
  const [note, setNote] = useState<string | null>(null);
  const text = part === "raw" ? plan.raw : part === "outline" ? planOutline(plan) : part === "sent" ? plan.explainSql : null;
  // Tables (bytecode, old MySQL EXPLAIN) are copied as tab-separated text.
  const table = part === "table" ? plan.table : part === "bytecode" ? plan.bytecode : null;
  const copyable = text ?? (table ? planTableText(table) : null);

  const flash = (s: string) => {
    setNote(s);
    window.setTimeout(() => setNote((n) => (n === s ? null : n)), 2200);
  };

  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex h-8 shrink-0 items-center gap-1 border-b border-border px-2">
        {parts.map((p) => (
          <button
            key={p.id}
            onClick={() => setPart(p.id)}
            className={cn(
              "h-5 rounded-[5px] px-2 text-xs text-muted-foreground hover:bg-hover hover:text-foreground",
              part === p.id && "bg-active text-foreground",
            )}
          >
            {p.label}
          </button>
        ))}
        <span className="ml-auto truncate pr-1 text-[11px] text-success">{note}</span>
        {copyable !== null && (
          <Button
            variant="ghost"
            size="sm"
            onClick={() => void onCopy(copyable).then(() => flash(tr("tabs.copied")))}
            title={table ? tr("explain.copyTabSeparatedTextPaste") : tr("explain.copyClipboard")}
          >
            <Copy />
            {tr("common.copy")}</Button>
        )}
        <Button
          variant="ghost"
          size="sm"
          title={tr("explain.saveDatabasesRawOutputFile")}
          onClick={() =>
            void onSave()
              .then((path) => path && flash(tr("explain.saved", { path })))
              .catch((e: { message?: string }) => flash(tr("explain.couldntSave", { message: e?.message ?? String(e) })))
          }
        >
          <Save />
          {tr("explain.saveFile")}</Button>
      </div>
      <div className="min-h-0 flex-1 overflow-auto">
        {text !== null ? (
          <pre className="selectable p-3 font-mono text-[11.5px] leading-[1.55] whitespace-pre">{text || tr("grid.empty")}</pre>
        ) : part === "table" && plan.table ? (
          <PlanTableView table={plan.table} />
        ) : part === "bytecode" && plan.bytecode ? (
          <PlanTableView table={plan.bytecode} mono />
        ) : null}
      </div>
    </div>
  );
}

/** Columns and rows (old MySQL's tabular EXPLAIN, SQLite bytecode). */
export function PlanTableView({ table, mono = false }: { table: PlanTable; mono?: boolean }) {
  return (
    <table className={cn("selectable w-max min-w-full border-collapse text-[11.5px] tabular-nums", mono && "font-mono")}>
      <thead className="sticky top-0 bg-background">
        <tr>
          {table.columns.map((c, i) => (
            <th key={i} className="border-b border-border px-2 py-1 text-left font-medium text-muted-foreground">
              {c}
            </th>
          ))}
        </tr>
      </thead>
      <tbody>
        {table.rows.map((r, i) => (
          <tr key={i} className="hover:bg-hover">
            {r.map((v, j) => (
              <td key={j} className={cn("border-b border-border/60 px-2 py-0.5 whitespace-nowrap", v === null && "text-faint-foreground")}>
                {v ?? "NULL"}
              </td>
            ))}
          </tr>
        ))}
      </tbody>
    </table>
  );
}
