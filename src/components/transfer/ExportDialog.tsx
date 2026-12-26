// Export settings: a query's full result, a table (whole or as filtered), several tables, or
// a MongoDB collection / query. The file is chosen when 导出 is pressed.
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { Download, Loader2 } from "lucide-react";
import { useEffect, useMemo, useState } from "react";

import { Hint, Row, Segmented, Toggle } from "@/components/connection/formBits";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { api } from "@/lib/api";
import {
  type CsvOptions,
  DEFAULT_CSV,
  type Ejson,
  EXPORT_FORMATS,
  type ExportFormat,
  type ExportOutput,
  type ExportSource,
  fileStamp,
  safeFileName,
  transferApi,
} from "@/lib/transfer";
import type { DbKind, TableRef } from "@/lib/types";
import { cn, formatCount } from "@/lib/utils";
import { saveDialog } from "@/lib/saveDialog";
import { useConnections } from "@/stores/connections";
import { type ExportTarget, useTransfers } from "@/stores/transfers";
import { tr } from "@/i18n";

// The last settings, for the next export (this run of the app only).
const last = {
  format: "csv" as ExportFormat,
  csv: { ...DEFAULT_CSV, bom: true } as CsvOptions,
  bigAsNumbers: false,
  ejson: "relaxed" as Ejson,
  rowsPerInsert: 100,
  createTable: false,
};

const DELIMITERS = [
  { value: ",", get label() { return tr("transfer.comma"); } },
  { value: ";", get label() { return tr("transfer.semicolon"); } },
  { value: "|", get label() { return tr("transfer.pipe"); } },
  { value: "\t", get label() { return tr("transfer.tab"); } },
];

export function ExportDialog() {
  const target = useTransfers((s) => s.exportTarget);
  const close = () => useTransfers.getState().openExport(null);
  return (
    <Dialog open={!!target} onOpenChange={(o) => !o && close()}>
      {target && <ExportBody key={JSON.stringify(target)} target={target} onClose={close} />}
    </Dialog>
  );
}

function describe(t: ExportTarget): { title: string; subtitle: string; name: string } {
  switch (t.kind) {
    case "query":
      return {
        title: tr("transfer.exportQueryResults"),
        subtitle: tr("transfer.runsQueryAgainOwnConnection", { shownRows: formatCount(t.shownRows) }),
        name: t.name,
      };
    case "table":
      return { title: tr("transfer.exportTable"), subtitle: tableLabel(t.table), name: t.table.name };
    case "tables":
      return { title: tr("transfer.exportTables"), subtitle: t.schema ? `${t.database} · ${t.schema}` : t.database, name: t.schema ?? t.database };
    case "collection":
      return { title: tr("transfer.exportCollection"), subtitle: `${t.database}.${t.collection}`, name: t.collection };
    case "mongoQuery":
      return { title: tr("transfer.exportQueryResults"), subtitle: tr("transfer.runsStatementAgainExportsAll"), name: t.name };
  }
}

function tableLabel(t: TableRef) {
  return [t.schema ?? t.database, t.name].filter(Boolean).join(".");
}

function ExportBody({ target, onClose }: { target: ExportTarget; onClose: () => void }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === target.connId));
  const kind: DbKind = cfg?.kind ?? "sqlite";
  const mongo = target.kind === "collection" || target.kind === "mongoQuery";
  const formats = mongo ? EXPORT_FORMATS.filter((f) => ["json", "jsonl", "csv"].includes(f.value)) : EXPORT_FORMATS;
  const info = describe(target);

  const [format, setFormat] = useState<ExportFormat>(
    formats.some((f) => f.value === last.format) ? last.format : formats[0].value,
  );
  const [csv, setCsv] = useState<CsvOptions>(last.csv);
  const [bigAsNumbers, setBigAsNumbers] = useState(last.bigAsNumbers);
  const [ejson, setEjson] = useState<Ejson>(last.ejson);
  const [sqlDialect, setSqlDialect] = useState<DbKind>(kind === "mongodb" || kind === "redis" ? "postgres" : kind);
  const [sqlTable, setSqlTable] = useState(target.kind === "table" ? target.table.name : "");
  const [rowsPerInsert, setRowsPerInsert] = useState(last.rowsPerInsert);
  const [createTable, setCreateTable] = useState(last.createTable);
  const filtered = target.kind === "table" && (!!target.filter || !!target.sort);
  const [scope, setScope] = useState<"filtered" | "all">(filtered ? "filtered" : "all");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // Several tables: a checklist (all by default, or the ones the sidebar had selected).
  const [tables, setTables] = useState<string[] | null>(null);
  const [checked, setChecked] = useState<Set<string>>(new Set());
  const [tableFilter, setTableFilter] = useState("");
  useEffect(() => {
    if (target.kind !== "tables") return;
    api.listTables(target.connId, target.database, target.schema).then(
      (list) => {
        const names = list.filter((t) => t.kind === "table").map((t) => t.name);
        setTables(names);
        setChecked(new Set(target.preselect?.length ? target.preselect : names));
      },
      (e) => setError((e as { message?: string }).message ?? String(e)),
    );
  }, [target]);
  const shownTables = useMemo(
    () => (tables ?? []).filter((t) => t.toLowerCase().includes(tableFilter.trim().toLowerCase())),
    [tables, tableFilter],
  );

  const multi = target.kind === "tables";
  const folder = multi && checked.size > 1 && !["xlsx", "sql"].includes(format);
  const csvLike = format === "csv" || format === "tsv";

  const submit = async () => {
    setError(null);
    const fmt = EXPORT_FORMATS.find((f) => f.value === format)!;
    let path: string | null;
    if (folder) {
      path = (await openDialog({ directory: true, multiple: false, title: tr("transfer.chooseFolderTheseFiles") })) as string | null;
    } else {
      const base = multi && checked.size === 1 ? [...checked][0] : info.name;
      path = await saveDialog({
        title: info.title,
        defaultPath: `${safeFileName(base)}-${fileStamp()}.${fmt.ext}`,
        filters: [{ name: fmt.filter, extensions: [fmt.ext] }],
      });
    }
    if (!path) return;
    Object.assign(last, { format, csv, bigAsNumbers, ejson, rowsPerInsert, createTable });
    const csvOpts: CsvOptions | null = csvLike ? { ...csv, delimiter: format === "tsv" ? "\t" : csv.delimiter } : null;
    const title = `${info.title.replace(tr("transfer.exportVerb"), tr("transfer.exportVerbSpaced"))}${multi ? tr("transfer.sizeInline", { size: checked.size }) : ` ${info.name}`} → ${fmt.label}`;
    setBusy(true);
    const { start } = useTransfers.getState();
    if (target.kind === "collection" || target.kind === "mongoQuery") {
      const source =
        target.kind === "collection"
          ? {
              kind: "collection" as const,
              database: target.database,
              collection: target.collection,
              filter: target.filter ?? null,
              sort: target.sort ?? null,
              projection: target.projection ?? null,
            }
          : { kind: "query" as const, database: target.database, statement: target.statement };
      void start({ kind: "export", title, connId: target.connId, path }, () =>
        transferApi.mongoExportStart(target.connId, target.kind === "mongoQuery" ? target.from : null, { source, format, path: path!, ejson, csv: csvOpts }),
      );
    } else {
      let source: ExportSource;
      let database: string | null;
      if (target.kind === "query") {
        source = { kind: "query", sql: target.sql };
        database = target.database;
      } else if (target.kind === "table") {
        source = scope === "filtered" ? { kind: "table", table: target.table, filter: target.filter || null, sort: target.sort } : { kind: "table", table: target.table };
        database = target.table.database;
      } else {
        const refs: TableRef[] = [...checked].map((name) => ({ database: target.database, schema: target.schema, name }));
        source = refs.length === 1 ? { kind: "table", table: refs[0] } : { kind: "tables", tables: refs };
        database = target.database;
      }
      const output: ExportOutput = {
        format,
        path,
        csv: csvOpts,
        json: format === "json" || format === "jsonl" ? { bigNumbersAsNumbers: bigAsNumbers } : null,
        sql: format === "sql" ? { dialect: sqlDialect, table: sqlTable.trim(), rowsPerInsert, createTable } : null,
      };
      void start({ kind: "export", title, connId: target.connId, path }, () =>
        transferApi.exportStart(target.connId, target.kind === "query" ? target.from : null, database, source, output),
      );
    }
    onClose();
  };

  const canSubmit = !busy && (!multi || checked.size > 0);

  return (
    <DialogContent className="max-w-[560px]" onOpenAutoFocus={(e) => e.preventDefault()}>
      <DialogHeader>
        <DialogTitle>{info.title}</DialogTitle>
        <DialogDescription className="truncate">{info.subtitle}</DialogDescription>
      </DialogHeader>
      <div className="grid grid-cols-[84px_minmax(0,1fr)] items-center gap-x-3 gap-y-3 px-5 pb-4 text-[13px]">
        {target.kind === "table" && filtered && (
          <Row label={tr("transfer.scope")}>
            <Segmented
              value={scope}
              onChange={setScope}
              options={[
                { value: "filtered", label: tr("transfer.currentFilterSort") },
                { value: "all", label: tr("transfer.wholeTable") },
              ]}
            />
          </Row>
        )}
        {multi && (
          <Row label={tr("transfer.tablesLabel")} top>
            <div className="flex flex-col gap-1.5">
              <div className="flex items-center gap-2">
                <Input
                  value={tableFilter}
                  onChange={(e) => setTableFilter(e.target.value)}
                  placeholder={tr("transfer.filterTableNames")}
                  className="h-6 text-xs"
                />
                <button
                  type="button"
                  className="shrink-0 text-xs text-primary hover:underline"
                  onClick={() => setChecked(new Set(tables ?? []))}
                >
                  {tr("conn.selectAll")}</button>
                <button type="button" className="shrink-0 text-xs text-primary hover:underline" onClick={() => setChecked(new Set())}>
                  {tr("conn.selectNone")}</button>
              </div>
              <div className="h-36 overflow-auto rounded-md border border-border bg-input py-1">
                {tables === null ? (
                  <div className="flex h-full items-center justify-center text-xs text-muted-foreground">
                    <Loader2 className="mr-1.5 size-3.5 animate-spin" />
                    {tr("transfer.readingTables")}</div>
                ) : (
                  shownTables.map((t) => (
                    <label key={t} className="flex h-6 items-center gap-2 px-2 text-[12.5px] hover:bg-hover">
                      <input
                        type="checkbox"
                        className="accent-primary"
                        checked={checked.has(t)}
                        onChange={(e) => {
                          const next = new Set(checked);
                          if (e.target.checked) next.add(t);
                          else next.delete(t);
                          setChecked(next);
                        }}
                      />
                      <span className="truncate font-mono text-[12px]">{t}</span>
                    </label>
                  ))
                )}
              </div>
              <span className="text-xs text-muted-foreground">
                {tr("transfer.tablesSelected", { size: checked.size, tablesCount: tables?.length ?? 0, folder: folder && tr("transfer.oneFilePerTableSaved"), multiNote: multi && format === "xlsx" && checked.size > 1 && tr("transfer.oneSheetPerTable"), multiNote2: multi && format === "sql" && checked.size > 1 && tr("transfer.writtenIntoOneSqlFile") })}
              </span>
            </div>
          </Row>
        )}
        <Row label={tr("transfer.format")}>
          <Segmented small value={format} onChange={setFormat} options={formats.map((f) => ({ value: f.value, label: f.label }))} />
        </Row>

        {csvLike && (
          <>
            {format === "csv" && (
              <Row label={tr("transfer.delimiter")}>
                <div className="flex items-center gap-2">
                  <Segmented
                    small
                    value={DELIMITERS.some((d) => d.value === csv.delimiter) ? csv.delimiter : "other"}
                    onChange={(v) => v !== "other" && setCsv({ ...csv, delimiter: v })}
                    options={[...DELIMITERS, { value: "other", label: tr("transfer.other") }]}
                  />
                  {!DELIMITERS.some((d) => d.value === csv.delimiter) && (
                    <Input
                      value={csv.delimiter}
                      maxLength={1}
                      onChange={(e) => setCsv({ ...csv, delimiter: e.target.value || "," })}
                      className="h-6 w-10 text-center font-mono text-xs"
                    />
                  )}
                </div>
              </Row>
            )}
            <Row label={tr("transfer.quotes")}>
              <div className="flex items-center gap-2">
                <Segmented
                  small
                  value={csv.quoteMode}
                  onChange={(quoteMode) => setCsv({ ...csv, quoteMode })}
                  options={[
                    { value: "minimal", label: tr("transfer.whenNeeded"), title: tr("transfer.onlyValuesDelimitersQuotesLine") },
                    { value: "nonNumeric", label: tr("transfer.nonNumeric"), title: tr("transfer.everythingExceptNumbersBooleansQuote") },
                    { value: "all", label: tr("transfer.all"), title: tr("transfer.everythingExceptNULLQuoted") },
                  ]}
                />
                <Segmented
                  small
                  value={csv.quote}
                  onChange={(quote) => setCsv({ ...csv, quote })}
                  options={[
                    { value: '"', label: '"' },
                    { value: "'", label: "'" },
                  ]}
                />
              </div>
            </Row>
            <Row label={tr("transfer.writeNULL")}>
              <div className="flex items-center gap-2">
                <Input
                  value={csv.nullText}
                  onChange={(e) => setCsv({ ...csv, nullText: e.target.value })}
                  placeholder={tr("transfer.emptyNothing")}
                  className="h-6 w-40 font-mono text-xs"
                />
                {["\\N", "NULL"].map((v) => (
                  <button key={v} type="button" className="font-mono text-xs text-primary hover:underline" onClick={() => setCsv({ ...csv, nullText: v })}>
                    {v}
                  </button>
                ))}
              </div>
            </Row>
            <Row label={tr("transfer.lineEndings")}>
              <Segmented
                small
                value={csv.lineEnding}
                onChange={(lineEnding) => setCsv({ ...csv, lineEnding })}
                options={[
                  { value: "\n", label: tr("transfer.lfMacOSLinux") },
                  { value: "\r\n", label: tr("transfer.crlfWindows") },
                ]}
              />
            </Row>
            <Row label={tr("design.options")}>
              <div className="flex flex-wrap items-center gap-x-5 gap-y-1.5">
                <label className="flex items-center gap-2">
                  <Toggle checked={csv.header} onChange={(header) => setCsv({ ...csv, header })} />
                  {tr("transfer.columnNamesFirstRow")}</label>
                <label className="flex items-center gap-2" title={tr("transfer.utf8BOMNonASCII")}>
                  <Toggle checked={csv.bom} onChange={(bom) => setCsv({ ...csv, bom })} />
                  {tr("transfer.excelUTF8BOM")}</label>
              </div>
            </Row>
            <Row label={tr("transfer.encoding")}>
              <span className="text-xs text-muted-foreground">UTF-8{csv.bom ? tr("transfer.bom") : ""}</span>
            </Row>
          </>
        )}

        {format === "xlsx" && (
          <Row label={tr("sidebar.notes")} top>
            <Hint>
              {tr("transfer.numbersWrittenNumbersDatesDates")}</Hint>
          </Row>
        )}

        {(format === "json" || format === "jsonl") &&
          (mongo ? (
            <Row label="Extended JSON">
              <div className="flex flex-col gap-1.5">
                <Segmented
                  small
                  value={ejson}
                  onChange={setEjson}
                  options={[
                    { value: "relaxed", label: tr("transfer.relaxedReadable") },
                    { value: "canonical", label: tr("transfer.canonicalKeepsAllTypes") },
                  ]}
                />
                <span className="text-xs text-muted-foreground">
                  {ejson === "relaxed"
                    ? tr("transfer.numbersDatesWrittenPlainJSON")
                    : tr("transfer.everyValueCarriesTypeNumberLong")}
                </span>
              </div>
            </Row>
          ) : (
            <Row label={tr("transfer.bigNumbers")}>
              <label className="flex items-center gap-2">
                <Toggle checked={bigAsNumbers} onChange={setBigAsNumbers} />
                {tr("transfer.writeBIGINTDECIMALNumbers")}<span className="text-xs text-muted-foreground">
                  {bigAsNumbers ? tr("transfer.readersLikeJavaScriptLosePrecision") : tr("transfer.stringsDefaultSoNoReader")}
                </span>
              </label>
            </Row>
          ))}

        {format === "jsonl" && !mongo && (
          <Row label={tr("sidebar.notes")}>
            <span className="text-xs text-muted-foreground">{tr("transfer.oneJSONObjectPerLine")}</span>
          </Row>
        )}

        {mongo && format === "csv" && (
          <Row label={tr("sidebar.notes")} top>
            <Hint>{tr("transfer.eachTopLevelFieldBecomes")}</Hint>
          </Row>
        )}

        {format === "sql" && (
          <>
            <Row label={tr("transfer.targetDialect")}>
              <Segmented
                small
                value={sqlDialect}
                onChange={setSqlDialect}
                options={[
                  { value: "mysql", label: "MySQL" },
                  { value: "postgres", label: "PostgreSQL" },
                  { value: "sqlite", label: "SQLite" },
                ]}
              />
            </Row>
            <Row label={tr("transfer.targetTableName")}>
              <Input
                value={sqlTable}
                onChange={(e) => setSqlTable(e.target.value)}
                placeholder={target.kind === "query" ? "exported" : tr("transfer.sameSourceTable")}
                className="h-6 w-56 font-mono text-xs"
              />
            </Row>
            <Row label={tr("transfer.eachINSERTHas")}>
              <div className="flex items-center gap-2">
                <Input
                  type="number"
                  min={1}
                  max={10000}
                  value={rowsPerInsert}
                  onChange={(e) => setRowsPerInsert(Math.max(1, Math.min(10000, Number(e.target.value) || 1)))}
                  className="h-6 w-20 text-right text-xs tabular-nums"
                />
                <span className="text-xs text-muted-foreground">{tr("explain.rowsUnit")}</span>
              </div>
            </Row>
            <Row label={tr("design.options")}>
              <label className="flex items-center gap-2">
                <Toggle checked={createTable} onChange={setCreateTable} />
                {tr("transfer.includeCREATETABLE")}<span className="text-xs text-muted-foreground">{tr("transfer.generatedResultsColumnTypes")}</span>
              </label>
            </Row>
          </>
        )}
        {error && (
          <Row label="">
            <span className="text-xs text-destructive">{error}</span>
          </Row>
        )}
      </div>
      <DialogFooter>
        <span className={cn("mr-auto text-[11.5px] text-muted-foreground")}>
          {tr("transfer.exportsBackgroundOwnConnectionStop")}</span>
        <Button variant="secondary" onClick={onClose}>
          {tr("tabs.cancel")}</Button>
        <Button disabled={!canSubmit} onClick={() => void submit().finally(() => setBusy(false))}>
          <Download />
          {folder ? tr("transfer.chooseFolderExport") : tr("sidebar.export")}
        </Button>
      </DialogFooter>
    </DialogContent>
  );
}
