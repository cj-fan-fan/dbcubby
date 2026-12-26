// "复制为": the selected cells (or the rows of the selected rows) as CSV, TSV, JSON, SQL INSERT
// statements or a Markdown table, formatted by the backend like the exports.
import { writeText } from "@/lib/clipboard";
import { ClipboardCopy } from "lucide-react";

import { ContextMenuItem, ContextMenuSub, ContextMenuSubContent, ContextMenuSubTrigger } from "@/components/ui/context-menu";
import { toDbError } from "@/lib/api";
import { type CopyFormat, transferApi } from "@/lib/transfer";
import type { Cell, DbKind } from "@/lib/types";
import { tr } from "@/i18n";

export interface CopyData {
  columns: { name: string; typeName: string }[];
  rows: Cell[][];
}

export const COPY_FORMATS: { format: CopyFormat; label: string }[] = [
  { format: "csv", label: "CSV" },
  { format: "tsv", get label() { return tr("transfer.tsvTabSeparated"); } },
  { format: "json", label: "JSON" },
  { format: "sql", label: "SQL INSERT" },
  { format: "markdown", get label() { return tr("transfer.markdownTable"); } },
];

/** Copies `data` in `format`; `notify` gets a one-line result for the grid's notice. */
export async function copyAs(
  format: CopyFormat,
  data: CopyData,
  dialect: DbKind,
  table: string | null,
  notify: (text: string) => void,
) {
  const label = COPY_FORMATS.find((f) => f.format === format)?.label ?? format;
  try {
    const r = await transferApi.copy({ format, dialect, columns: data.columns, rows: data.rows, table });
    await writeText(r.text).catch(() => navigator.clipboard?.writeText(r.text));
    const n = data.rows.length;
    notify(
      tr("transfer.copiedRows", { n, label, blobNote: (r.incompleteBlobs > 0 ? tr("transfer.binaryValuesWereOnlyPartly", { incompleteBlobs: r.incompleteBlobs }) : "") }),
    );
  } catch (e) {
    notify(tr("transfer.couldntCopy", { message: toDbError(e).message }));
  }
}

/**
 * The submenu. `data()` is read when a format is picked; null (nothing selected) disables it.
 * `table` names the INSERT target (a query result has none: `exported`).
 */
export function CopyAsSub({
  data,
  dialect,
  table,
  notify,
}: {
  data: () => CopyData | null;
  dialect: DbKind;
  table: string | null;
  notify: (text: string) => void;
}) {
  const current = data();
  return (
    <ContextMenuSub>
      <ContextMenuSubTrigger disabled={!current || current.rows.length === 0}>
        <ClipboardCopy />
        {tr("transfer.copy", { rows: current && current.rows.length > 1 ? tr("transfer.rows", { rowsCount: current.rows.length }) : "" })}
      </ContextMenuSubTrigger>
      <ContextMenuSubContent>
        {COPY_FORMATS.map((f) => (
          <ContextMenuItem
            key={f.format}
            onSelect={() => {
              const d = data();
              if (d) void copyAs(f.format, d, dialect, table, notify);
            }}
          >
            {f.label}
          </ContextMenuItem>
        ))}
      </ContextMenuSubContent>
    </ContextMenuSub>
  );
}
