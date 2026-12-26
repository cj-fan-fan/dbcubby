// Parts shared by the three test data dialogs (tables, MongoDB, Redis).
import { Dices, ShieldAlert } from "lucide-react";

import { Segmented } from "@/components/connection/formBits";
import { Input } from "@/components/ui/input";
import { tabActions } from "@/lib/commands";
import type { Locale } from "@/lib/datagen";
import { randomSeed } from "@/lib/datagen";
import { cn } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";
import { tr } from "@/i18n";

export const selectClass =
  "h-6 min-w-0 rounded-md border border-input-border bg-input px-1 text-[12px] text-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring/40 disabled:opacity-50";

export const numClass = "h-6 px-1.5 text-right text-xs tabular-nums";

/** Production connection: nothing can be generated (the backend refuses too). */
export function ProdBanner({ reason }: { reason: string }) {
  return (
    <div className="mx-5 mb-3 flex items-start gap-2 rounded-md bg-prod/10 px-3 py-2 text-[12.5px] text-prod">
      <ShieldAlert className="mt-px size-4 shrink-0" />
      <span>
        <b className="font-semibold">{tr("datagen.reasonStop", { reason })}</b>
        {tr("datagen.testDataOnlyWrittenConnections")}</span>
    </div>
  );
}

export function LocalePicker({ value, onChange }: { value: Locale; onChange: (l: Locale) => void }) {
  return (
    <Segmented
      small
      value={value}
      onChange={onChange}
      options={[
        { value: "zh", label: tr("datagen.chinese"), title: tr("datagen.chineseNamesAddressesChinaChinese") },
        { value: "en", label: "English", title: tr("datagen.englishNamesUSAddressesPhone") },
      ]}
    />
  );
}

/** The seed: the same seed and settings give the same data (preview = the start of the run). */
export function SeedField({ value, onChange }: { value: string; onChange: (s: string) => void }) {
  return (
    <span className="flex items-center gap-1">
      <Input
        value={value}
        onChange={(e) => onChange(e.target.value.replace(/\D/g, "").slice(0, 16))}
        className={cn(numClass, "w-28")}
        aria-label={tr("datagen.seedLabel")}
        title={tr("datagen.sameSeedSettingsGenerateSame")}
      />
      <button
        type="button"
        className="rounded p-1 text-muted-foreground hover:bg-hover hover:text-foreground"
        title={tr("datagen.newSeed")}
        aria-label={tr("datagen.newSeed")}
        onClick={() => onChange(String(randomSeed()))}
      >
        <Dices className="size-3.5" />
      </button>
    </span>
  );
}

/** Preview rows as a plain table. */
export function PreviewGrid({ columns, rows }: { columns: string[]; rows: (string | null)[][] }) {
  return (
    <div className="selectable max-h-full overflow-auto">
      <table className="border-separate border-spacing-0 font-mono text-[11.5px]">
        <thead className="sticky top-0 bg-muted">
          <tr>
            {columns.map((c) => (
              <th key={c} className="border-b border-border px-2 py-1 text-left font-medium whitespace-nowrap">
                {c}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((r, i) => (
            <tr key={i} className="odd:bg-transparent even:bg-muted/40">
              {r.map((v, j) => (
                <td
                  key={j}
                  className={cn("max-w-[260px] truncate px-2 py-0.5 whitespace-nowrap", v === null && "text-muted-foreground italic")}
                  title={v ?? "NULL"}
                >
                  {v ?? "NULL"}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

/** After a run: the sidebar, and open tabs of the tables / collection that got rows. */
export function refreshAfter(connId: string, database: string, schema: string | null, names: string[], mongo = false) {
  void useConnections.getState().refresh(connId, database, mongo ? null : schema);
  const tabs = useTabs.getState();
  for (const t of tabs.tabs) {
    if (t.connId !== connId) continue;
    if (t.kind === "collection" && t.database === database && names.includes(t.collection)) tabActions(t.id)?.refresh?.();
    if (t.kind === "table" && t.table.database === database && names.includes(t.table.name))
      void tabs.reloadAfterChange(t.id);
  }
}
