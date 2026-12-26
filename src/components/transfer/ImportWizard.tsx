// Import wizard: file and target → preview (encoding, delimiter, header) → column mapping →
// write mode → error handling, then a background job.
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { AlertTriangle, ArrowRight, Check, ChevronLeft, FolderOpen, Loader2, Upload, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { Hint, Segmented, Toggle } from "@/components/connection/formBits";
import { askEncoding } from "@/components/transfer/encodingQuestion";
import { ENCODINGS } from "@/components/transfer/encodings";
import { Button } from "@/components/ui/button";
import { confirmAction, promptText } from "@/components/ui/confirm";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { ProdBadge } from "@/components/ui/toolbar";
import { api, toDbError } from "@/lib/api";
import { tabActions } from "@/lib/commands";
import { cellText, parseJson } from "@/lib/ejson";
import {
  type DateFormat,
  type FieldKind,
  fileFormatOf,
  type FileSpec,
  IMPORT_FILTERS,
  type ImportMode,
  type ImportRequest,
  bsonLabel,
  inferredLabel,
  type MongoImport,
  type OnError,
  type ImportStart,
  importFilled,
  type Preview,
  transferApi,
} from "@/lib/transfer";
import type { ColumnInfo, DbError, TableRef } from "@/lib/types";
import { basename, cn, formatBytes, formatCount } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { useTabs } from "@/stores/tabs";
import { type ImportTarget, useTransfers } from "@/stores/transfers";
import { seenOf } from "@/lib/place";
import { tr, trx } from "@/i18n";

export function ImportWizard() {
  const target = useTransfers((s) => s.importTarget);
  const close = () => useTransfers.getState().openImport(null);
  return (
    <Dialog open={!!target} onOpenChange={(o) => !o && close()}>
      {target && <ImportBody key={JSON.stringify(target)} target={target} onClose={close} />}
    </Dialog>
  );
}

const steps = () => [tr("transfer.fileTarget"), tr("transfer.preview"), tr("transfer.columnMapping"), tr("transfer.writeMode"), tr("transfer.error")];

const DATE_FORMATS: { value: DateFormat; label: string }[] = [
  { value: "auto", get label() { return tr("transfer.yearFirst"); } },
  { value: "dmy", get label() { return tr("transfer.dayMonth"); } },
  { value: "mdy", get label() { return tr("transfer.monthDay"); } },
  { value: "compact", get label() { return tr("transfer.compact"); } },
];

const FIELD_KINDS: { value: FieldKind; label: string }[] = [
  { value: "auto", get label() { return tr("tabs.auto"); } },
  { value: "string", get label() { return tr("transfer.string"); } },
  { value: "int", get label() { return tr("transfer.integer"); } },
  { value: "double", get label() { return tr("transfer.double"); } },
  { value: "decimal", label: "Decimal128" },
  { value: "bool", get label() { return tr("library.boolean"); } },
  { value: "date", get label() { return tr("transfer.date"); } },
  { value: "json", label: "JSON" },
];

const SKIP = "\u0000skip";

interface NewCol {
  name: string;
  type: string;
  pk: boolean;
}

function stem(path: string) {
  return basename(path).replace(/\.[^.]+$/, "").replace(/[^\p{L}\p{N}_]+/gu, "_").replace(/^_+|_+$/g, "") || "imported";
}

function ImportBody({ target, onClose }: { target: ImportTarget; onClose: () => void }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === target.connId));
  const kind = cfg?.kind ?? "sqlite";
  const mongo = kind === "mongodb";
  const prod = cfg?.environment === "prod";
  const database = target.database ?? (kind === "sqlite" ? "main" : (cfg?.database ?? ""));
  const schema = kind === "postgres" ? (target.schema ?? "public") : null;

  const resume = target.resume;
  const [step, setStep] = useState(resume ? 1 : 0);
  const [path, setPath] = useState<string | null>(target.file ?? null);
  // Bumped on every pick: choosing the same file again re-reads it (it may have been edited).
  const [picks, setPicks] = useState(target.file ? 1 : 0);
  // Target.
  const [tables, setTables] = useState<string[] | null>(null);
  const [newTable, setNewTable] = useState(resume?.newTable ?? (!target.table && !mongo));
  const [tableName, setTableName] = useState(target.table ?? "");
  const [newName, setNewName] = useState(resume?.newName ?? (target.file ? stem(target.file) : ""));
  const [targetCols, setTargetCols] = useState<ColumnInfo[] | null>(null);
  // Preview.
  const [spec, setSpec] = useState<FileSpec | null>(null);
  const [preview, setPreview] = useState<Preview | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<DbError | null>(null);
  const [dateFormat, setDateFormat] = useState<DateFormat>(resume?.dateFormat ?? "auto");
  // Mapping.
  const [mapTo, setMapTo] = useState<string[]>([]);
  const [newCols, setNewCols] = useState<NewCol[]>([]);
  const [kinds, setKinds] = useState<FieldKind[]>([]);
  const [nullText, setNullText] = useState(resume?.nullText ?? "");
  // Mode.
  const [mode, setMode] = useState<ImportMode>(resume?.mode ?? "append");
  const [truncateOk, setTruncateOk] = useState(false);
  const [onError, setOnError] = useState<OnError>(resume?.onError ?? "rollback");
  // The target as it was right after the file was chosen: anything filled in since isn't lost to
  // a click beside the dialog or Esc, and closing asks first (1.17.0).
  const [first, setFirst] = useState<ImportStart | null>(null);
  useEffect(() => {
    if (picks === 1 && !first) setFirst({ newTable, tableName, newName });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [picks]);
  const filled = importFilled({ step, resumed: !!resume, first, now: { newTable, tableName, newName } });
  const askClose = async () => {
    if (filled) {
      const ok = await confirmAction({
        title: tr("transfer.discardImportTitle"),
        message: tr("transfer.discardImportMessage"),
        confirmLabel: tr("transfer.discardImport"),
        focusCancel: true,
        summary: null,
      });
      if (!ok) return;
    }
    onClose();
  };

  const chooseFile = useCallback(async () => {
    const p = await openDialog({ title: tr("transfer.chooseFileImport"), multiple: false, directory: false, filters: IMPORT_FILTERS });
    if (typeof p !== "string") return false;
    setPath(p);
    setPicks((n) => n + 1);
    setPreview(null);
    setSpec(null);
    setError(null);
    if (!newName) setNewName(stem(p));
    return true;
  }, [newName]);

  // The file first, like the other dialogs; once only (StrictMode runs mount effects twice in
  // development).
  const asked = useRef(false);
  useEffect(() => {
    if (asked.current || target.file) return;
    asked.current = true;
    void chooseFile().then((ok) => !ok && onClose());
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Tables / collections of the target database.
  useEffect(() => {
    if (mongo) {
      api.mongoListCollections(target.connId, database, false).then(
        (list) => setTables(list.filter((c) => c.kind === "collection").map((c) => c.name)),
        () => setTables([]),
      );
    } else {
      api.listTables(target.connId, database, schema).then(
        (list) => setTables(list.filter((t) => t.kind === "table").map((t) => t.name)),
        () => setTables([]),
      );
    }
  }, [target.connId, database, schema, mongo]);

  const tableRef: TableRef = { database, schema, name: newTable ? newName.trim() : tableName };

  // Columns of an existing target table (mapping, upsert key).
  useEffect(() => {
    setTargetCols(null);
    if (mongo || newTable || !tableName) return;
    api.listColumns(target.connId, { database, schema, name: tableName }).then(setTargetCols, (e) => setError(toDbError(e)));
  }, [mongo, newTable, tableName, target.connId, database, schema]);

  const loadPreview = useCallback(
    async (s: FileSpec | null, guess: boolean, df: DateFormat = dateFormat) => {
      if (!path) return;
      const format = s?.format ?? fileFormatOf(path);
      if (!format) {
        setError({ kind: "query", message: tr("transfer.unknownFileType"), hint: tr("transfer.csvTSVExcelXlsxJSON") });
        return;
      }
      setLoading(true);
      setError(null);
      try {
        const p = await transferApi.importPreview(s ?? { path, format, header: true }, df, guess, kind);
        setPreview(p);
        setSpec(p.spec);
      } catch (e) {
        setError(toDbError(e));
      } finally {
        setLoading(false);
      }
    },
    [path, dateFormat, mongo, kind],
  );

  useEffect(() => {
    // (The same file as before keeps its settings; a newly picked one is looked at afresh.)
    const before = picks === 1 ? resume?.spec : undefined;
    if (path) void loadPreview(before ?? null, !before);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [path, picks]);

  const json = spec?.format === "json" || spec?.format === "jsonl";
  const columns = useMemo(() => preview?.columns ?? [], [preview]);

  // A new preview (or target) → mapping by name.
  useEffect(() => {
    if (!preview) return;
    const names = preview.columns.map((c) => c.name);
    setNewCols(
      names.map((n, i) => ({
        name: n,
        type: preview.typeNames[i] ?? "TEXT",
        pk: /^id$/i.test(n) && ["int", "bigInt"].includes(preview.columns[i].inferred.kind),
      })),
    );
    setKinds(names.map(() => "auto"));
    // A new table or a collection takes every column; an existing table matches by name.
    const lower = new Map((targetCols ?? []).map((c) => [c.name.toLowerCase(), c.name]));
    setMapTo(names.map((n) => (mongo || newTable ? n : (lower.get(n.toLowerCase()) ?? SKIP))));
  }, [preview, targetCols, mongo, newTable]);

  const included = mongo
    ? mapTo.filter((t) => t !== SKIP).length
    : newTable
      ? newCols.filter((_, i) => mapTo[i] !== SKIP).length
      : mapTo.filter((t) => t !== SKIP).length;
  const dupTargets = useMemo(() => {
    const seen = new Set<string>();
    const dup = new Set<string>();
    mapTo.forEach((t, i) => {
      const name = newTable && !mongo ? newCols[i]?.name : t;
      if (t === SKIP || !name) return;
      if (seen.has(name)) dup.add(name);
      seen.add(name);
    });
    return dup;
  }, [mapTo, newCols, newTable, mongo]);
  const keyCols = (targetCols ?? []).filter((c) => c.primaryKey).map((c) => c.name);
  const upsertOk = mongo || keyCols.length > 0;
  // A new table or collection is just written; the mode step is skipped.
  const skipMode = newTable;

  const targetLabel = mongo
    ? `${database}.${newTable ? newName : tableName}`
    : [schema ?? (kind === "sqlite" ? null : database), tableRef.name].filter(Boolean).join(".");
  const modeLabel = mode === "append" ? tr("transfer.append") : mode === "truncate" ? tr("transfer.emptyThenImport") : mongo ? tr("transfer.updateInsertId") : tr("transfer.updateInsertPrimaryKey");

  // ---- Step checks ---------------------------------------------------------------------

  const stepError = (s: number): string | null => {
    if (s === 0) {
      if (!path) return tr("transfer.chooseFile");
      if (newTable && !newName.trim()) return mongo ? tr("transfer.enterCollectionName") : tr("transfer.enterNewTablesName");
      if (!newTable && !tableName) return mongo ? tr("transfer.chooseCollection") : tr("transfer.chooseTableImportInto");
      if (newTable && !mongo && tables?.includes(newName.trim())) return tr("transfer.tableAlreadyExistsChooseExisting", { newName: newName.trim() });
    }
    if (s === 1 && (!preview || loading)) return loading ? tr("grid.reading") : tr("transfer.previewFailed");
    if (s === 2 && !(mongo && json)) {
      if (included === 0) return tr("transfer.importLeastOneColumn");
      if (dupTargets.size > 0) return tr("transfer.duplicateTargetColumns", { list: [...dupTargets].join(tr("common.listSep")) });
      if (newTable && !mongo && newCols.some((c, i) => mapTo[i] !== SKIP && (!c.name.trim() || !c.type.trim())))
        return tr("transfer.everyColumnNewTableNeeds");
    }
    if (s === 3) {
      if (mode === "truncate" && !truncateOk) return tr("transfer.checkBoxConfirmBeforeEmptying");
      if (mode === "upsert" && !upsertOk) return tr("transfer.tableHasNoPrimaryKey");
    }
    return null;
  };
  const blocked = stepError(step);

  // ---- Start ---------------------------------------------------------------------------

  const start = async () => {
    if (!path || !spec || !preview) return;
    const fileName = basename(path);
    // Production: name the table and the mode; clearing a table asks for its name.
    if (prod) {
      const ok = await confirmAction({
        title: tr("transfer.importIntoProductionDatabase"),
        message: tr("transfer.connectionMarkedProductionImportInto", { fileName, targetLabel, modeLabel }),
        detail: tr("transfer.modeError", { name: cfg?.name, targetLabel, modeLabel, onError: onError === "rollback" ? tr("transfer.rollBackEverything") : tr("transfer.skipFailedRows") }),
        confirmLabel: tr("transfer.import"),
        tone: "prod",
      });
      if (!ok) return;
    }
    if (mode === "truncate") {
      const name = tableRef.name;
      const typed = await promptText({
        title: prod ? tr("transfer.emptyProductionTable") : tr("tabs.emptyTable"),
        message: tr("transfer.allDeletedBeforeImportingType", { targetLabel, recoverNote: mongo ? tr("transfer.documentsCantRecovered") : tr("transfer.rowsRestoredIfImportFails"), targetWord: mongo ? tr("transfer.collection") : tr("run.table"), name }),
        label: mongo ? tr("transfer.collectionName") : tr("transfer.tableName"),
        placeholder: name,
        confirmLabel: tr("transfer.emptyImport"),
        mono: true,
        validate: (v) => (v.trim() === name ? null : tr("transfer.typeContinue", { name })),
      });
      if (typed === null) return;
    }

    const sourceColumns = columns.map((c) => c.name);
    const nullValue = nullText.trim() === "" ? null : nullText;
    const refresh = () => {
      void useConnections.getState().refresh(target.connId, database, mongo ? null : schema);
      const tabs = useTabs.getState();
      for (const t of tabs.tabs) {
        if (t.kind === "collection" && t.connId === target.connId && t.database === database && t.collection === tableRef.name)
          tabActions(t.id)?.refresh?.();
        if (t.kind === "table" && t.connId === target.connId && t.table.name === tableRef.name && t.table.database === database)
          void tabs.reloadAfterChange(t.id);
      }
    };
    const title = tr("transfer.importFilename", { fileName, targetLabel });
    // Started once, and once more after the question about the encoding.
    const run = (file: FileSpec, begin: (file: FileSpec) => Promise<string>) =>
      void useTransfers.getState().start({ kind: "import", title, connId: target.connId, path }, () => begin(file), (d) => {
        const other = () =>
          useTransfers.getState().openImport({
            ...target,
            table: newTable ? null : tableName,
            file: path,
            resume: { spec, newTable, newName, nullText, dateFormat, mode, onError },
          });
        if (!askEncoding(d, fileName, () => run({ ...file, encoding: "gb18030", encodingAuto: false }, begin), other)) refresh();
      });
    if (mongo) {
      const request: MongoImport = {
        file: spec,
        sourceColumns,
        database,
        collection: tableRef.name,
        mapping: json ? [] : mapTo.flatMap((t, i) => (t === SKIP ? [] : [{ source: i, target: t, kind: kinds[i] ?? "auto" }])),
        nullText: nullValue,
        dateFormat,
        mode: newTable ? "append" : mode,
        onError,
      };
      run(spec, (file) => transferApi.mongoImportStart(target.connId, seenOf(target.from), { ...request, file }));
    } else {
      const request: ImportRequest = {
        file: spec,
        sourceColumns,
        target: tableRef,
        create: newTable
          ? {
              columns: newCols.filter((_, i) => mapTo[i] !== SKIP).map((c) => ({ name: c.name.trim(), typeName: c.type.trim() })),
              primaryKey: newCols.filter((c, i) => mapTo[i] !== SKIP && c.pk).map((c) => c.name.trim()),
            }
          : null,
        mapping: newTable
          ? newCols.flatMap((c, i) => (mapTo[i] === SKIP ? [] : [{ source: i, target: c.name.trim() }]))
          : mapTo.flatMap((t, i) => (t === SKIP ? [] : [{ source: i, target: t }])),
        nullText: nullValue,
        dateFormat,
        mode: newTable ? "append" : mode,
        onError,
      };
      run(spec, (file) =>
        transferApi.importStart(target.connId, seenOf(target.from, kind === "sqlite" || !!database), kind === "sqlite" ? null : database, { ...request, file }),
      );
    }
    onClose();
  };

  if (!path) return null;

  return (
    <DialogContent
      className="flex max-h-[86vh] max-w-[760px] flex-col"
      hideClose
      onOpenAutoFocus={(e) => e.preventDefault()}
      onEscapeKeyDown={(e) => filled && e.preventDefault()}
      onInteractOutside={(e) => filled && e.preventDefault()}
    >
      <button
        className="absolute top-3 right-3 rounded-md p-1 text-muted-foreground hover:bg-hover hover:text-foreground"
        aria-label={tr("common.close")}
        onClick={() => void askClose()}
      >
        <X className="size-4" />
      </button>
      <DialogHeader className="pb-2">
        <DialogTitle className="flex items-center gap-2">
          {tr("transfer.importData")}{prod && <ProdBadge />}
        </DialogTitle>
        <DialogDescription className="truncate">
          {cfg?.name} · {basename(path)}
          {preview && ` · ${formatBytes(preview.fileSize)}`}
        </DialogDescription>
      </DialogHeader>
      <Stepper step={step} onStep={(s) => s < step && setStep(s)} />
      <div className="min-h-0 flex-1 overflow-auto px-5 py-3 text-[13px]">
        {step === 0 && (
          <div className="grid grid-cols-[84px_minmax(0,1fr)] items-center gap-x-3 gap-y-3">
            <span className="text-right text-xs text-muted-foreground">{tr("transfer.file")}</span>
            <div className="flex min-w-0 items-center gap-2">
              <span className="min-w-0 truncate font-mono text-xs" title={path}>
                {path}
              </span>
              <Button variant="ghost" size="sm" className="ml-auto" onClick={() => void chooseFile()}>
                <FolderOpen />
                {tr("transfer.change")}</Button>
            </div>
            <span className="text-right text-xs text-muted-foreground">{tr("transfer.importInto")}</span>
            <Segmented
              value={newTable ? "new" : "existing"}
              onChange={(v) => setNewTable(v === "new")}
              options={
                mongo
                  ? [
                      { value: "existing", label: tr("transfer.existingCollection") },
                      { value: "new", label: tr("transfer.newCollection") },
                    ]
                  : [
                      { value: "existing", label: tr("transfer.existingTable") },
                      { value: "new", label: tr("transfer.newTable") },
                    ]
              }
            />
            <span className="text-right text-xs text-muted-foreground">{mongo ? tr("explain.collection") : tr("common.table")}</span>
            {newTable ? (
              <div className="flex items-center gap-2">
                <Input value={newName} onChange={(e) => setNewName(e.target.value)} className="h-7 w-64 font-mono text-xs" />
                <span className="text-xs text-muted-foreground">
                  {kind === "postgres" ? tr("transfer.in", { database, schema }) : kind === "sqlite" ? "" : tr("transfer.database", { database })}
                  {/* SQLite has no database to name first: the hint stands alone, without a leading "，". */}
                  {!mongo && tr(kind === "sqlite" ? "transfer.adjustColumnsTypesColumnMappingAlone" : "transfer.adjustColumnsTypesColumnMapping")}
                </span>
              </div>
            ) : (
              <select
                value={tableName}
                onChange={(e) => setTableName(e.target.value)}
                className="h-7 w-72 rounded-md border border-input-border bg-input px-2 font-mono text-xs"
              >
                <option value="">{tables === null ? tr("grid.reading") : mongo ? tr("transfer.chooseCollection") : tr("transfer.chooseTable")}</option>
                {(tables ?? []).map((t) => (
                  <option key={t} value={t}>
                    {t}
                  </option>
                ))}
              </select>
            )}
          </div>
        )}

        {step === 1 && (
          <PreviewStep
            spec={spec}
            preview={preview}
            loading={loading}
            onSpec={(s) => void loadPreview(s, false)}
          />
        )}

        {step === 2 && preview && (
          <div className="flex flex-col gap-3">
            {mongo && json ? (
              <Hint>{tr("transfer.eachObjectJSONFileImported")}</Hint>
            ) : (
              <>
              {newTable && !mongo && (
                <Hint>
                  {preview.sampledAll
                    ? tr("transfer.columnTypesInferredAllRows")
                    : tr("transfer.columnTypes")}
                </Hint>
              )}
              <MappingTable
                preview={preview}
                mongo={mongo}
                newTable={newTable && !mongo}
                targetCols={targetCols}
                mapTo={mapTo}
                setMapTo={setMapTo}
                newCols={newCols}
                setNewCols={setNewCols}
                kinds={kinds}
                setKinds={setKinds}
                dup={dupTargets}
              />
              </>
            )}
            {!(mongo && json) && (
              <div className="grid grid-cols-[84px_minmax(0,1fr)] items-center gap-x-3 gap-y-2.5">
                <span className="text-right text-xs text-muted-foreground">{tr("transfer.nullMeans")}</span>
                <div className="flex items-center gap-2">
                  <Input
                    value={nullText}
                    onChange={(e) => setNullText(e.target.value)}
                    placeholder={tr("transfer.emptyField")}
                    className="h-6 w-28 font-mono text-xs"
                  />
                  {["NULL", "\\N"].map((v) => (
                    <button key={v} type="button" className="font-mono text-xs text-primary hover:underline" onClick={() => setNullText(v)}>
                      {v}
                    </button>
                  ))}
                  <span className="text-xs text-muted-foreground">{tr("transfer.unquotedEmptyFieldsAlwaysNULL")}</span>
                </div>
                <span className="text-right text-xs text-muted-foreground">{tr("transfer.dateFormat")}</span>
                <select
                  value={dateFormat}
                  onChange={(e) => {
                    const df = e.target.value as DateFormat;
                    setDateFormat(df);
                    void loadPreview(spec, false, df);
                  }}
                  className="h-7 w-80 rounded-md border border-input-border bg-input px-2 text-xs"
                >
                  {DATE_FORMATS.map((d) => (
                    <option key={d.value} value={d.value}>
                      {d.label}
                    </option>
                  ))}
                </select>
              </div>
            )}
          </div>
        )}

        {step === 3 && (
          <div className="flex flex-col gap-2.5">
                <ModeOption
                  value="append"
                  current={mode}
                  onPick={setMode}
                  title={tr("transfer.append")}
                  text={tr("transfer.addsFilesRowsExistingStay", { targetLabel, unit: mongo ? tr("transfer.documents") : tr("explain.rowsUnit") })}
                />
                <ModeOption
                  value="upsert"
                  current={mode}
                  onPick={setMode}
                  disabled={!upsertOk}
                  title={mongo ? tr("transfer.updateInsertId") : tr("transfer.updateInsertPrimaryKey")}
                  text={
                    mongo
                      ? tr("transfer.documentsSameIdReplacedWhole")
                      : keyCols.length
                        ? tr("transfer.rowsSamePrimaryKeyUpdated", { keyCols: keyCols.join(", ") })
                        : tr("transfer.tableHas")
                  }
                />
                <ModeOption
                  value="truncate"
                  current={mode}
                  onPick={(m) => {
                    setMode(m);
                    setTruncateOk(false);
                  }}
                  danger
                  title={tr("transfer.emptyThenImport")}
                  text={tr("transfer.deletesAllFirstThenImports", { targetLabel, unit: mongo ? tr("transfer.documents") : tr("explain.rowsUnit"), txNote: mongo ? tr("transfer.mongoDBHasNoTransactionHere") : tr("transfer.sameTransactionImportRestoredIf") })}
                />
                {mode === "truncate" && (
                  <label className="ml-7 flex w-fit items-center gap-2 text-[12.5px] font-medium text-destructive">
                    <input type="checkbox" className="accent-[var(--prod)]" checked={truncateOk} onChange={(e) => setTruncateOk(e.target.checked)} />
                    {tr("transfer.iConfirmEmptyingFirst", { targetLabel })}
                  </label>
                )}
          </div>
        )}

        {step === 4 && (
          <div className="flex flex-col gap-2.5">
            <ModeOption
              value="rollback"
              current={onError}
              onPick={setOnError}
              title={tr("transfer.rollBackEverythingRecommended")}
              text={
                mongo
                  ? mode === "append" || newTable
                    ? tr("transfer.stopsFirstErrorDeletesDocuments")
                    : tr("transfer.stopsFirst")
                  : tr("transfer.wholeImportOneTransactionAny")
              }
            />
            <ModeOption
              value="skip"
              current={onError}
              onPick={setOnError}
              title={tr("transfer.skipFailedRows")}
              text={tr("transfer.otherRowsImportUsualFailed", { path: stem(path) })}
            />
            <div className="mt-2 rounded-lg border border-border bg-muted/50 px-3 py-2.5 text-[12.5px] leading-relaxed">
              <div className="mb-1 font-medium">{tr("transfer.aboutRun")}</div>
              <div>
                {trx("transfer.importBasename", { file: <b className="font-medium">{basename(path)}</b>, rows: preview?.more ? tr("transfer.allRows") : tr("transfer.rowscountInline", { rowsCount: formatCount(preview?.rows.length ?? 0) }), target: <b className="font-medium">
                  {cfg?.name} · {targetLabel}
                </b>, newNote: newTable && (mongo ? tr("transfer.newCollectionInline") : tr("transfer.newTableColumns", { included })) })}
              </div>
              <div className="text-muted-foreground">
                {tr("transfer.modeErrorWrittenBatchesBound", { mode: newTable ? (mongo ? tr("transfer.newCollection") : tr("transfer.newTable")) : modeLabel, onError: onError === "rollback" ? tr("transfer.rollBackEverything") : tr("transfer.skipRecord"), stopNote: mongo ? "" : tr("transfer.stopRollBack") })}
              </div>
            </div>
          </div>
        )}

        {error && step <= 2 && (
          <div className="selectable mt-3 flex items-start gap-1.5 rounded-md bg-destructive/10 px-2.5 py-1.5 text-xs text-destructive">
            <AlertTriangle className="mt-px size-3.5 shrink-0" />
            <span className="min-w-0">
              {error.message}
              {error.hint && <span className="block text-muted-foreground">{error.hint}</span>}
            </span>
          </div>
        )}
      </div>
      <DialogFooter>
        {blocked && step > 0 && !loading ? (
          <span className="mr-auto truncate text-[11.5px] text-warning">{blocked}</span>
        ) : (
          <span className="mr-auto text-[11.5px] text-muted-foreground">
            {tr("transfer.step", { step: step + 1, STEPSCount: steps().length })}</span>
        )}
        <Button variant="ghost" onClick={() => void askClose()}>
          {tr("common.cancel")}
        </Button>
        {step > 0 && (
          <Button variant="secondary" onClick={() => setStep(step === 4 && skipMode ? 2 : step - 1)}>
            <ChevronLeft />
            {tr("transfer.back")}</Button>
        )}
        {step < steps().length - 1 ? (
          <Button
            disabled={!!blocked}
            title={blocked ?? undefined}
            onClick={() => setStep(step === 2 && skipMode ? 4 : step + 1)}
          >
            {tr("common.next")}<ArrowRight />
          </Button>
        ) : (
          <Button disabled={!!blocked} onClick={() => void start()}>
            <Upload />
            {tr("transfer.startImport")}</Button>
        )}
      </DialogFooter>
    </DialogContent>
  );
}

function Stepper({ step, onStep }: { step: number; onStep: (s: number) => void }) {
  return (
    <div className="flex items-center gap-1 border-y border-border bg-muted/40 px-5 py-2">
      {steps().map((s, i) => (
        <div key={s} className="flex items-center gap-1">
          {i > 0 && <span className="mx-1 h-px w-4 bg-border-strong" />}
          <button
            type="button"
            disabled={i >= step}
            onClick={() => onStep(i)}
            className={cn(
              "flex items-center gap-1.5 rounded-full px-1.5 py-0.5 text-xs",
              i === step ? "font-medium text-foreground" : i < step ? "text-primary hover:bg-hover" : "text-muted-foreground",
            )}
          >
            <span
              className={cn(
                "flex size-4 items-center justify-center rounded-full text-[10px] tabular-nums",
                i === step ? "bg-primary text-primary-foreground" : i < step ? "bg-primary/15 text-primary" : "bg-muted text-muted-foreground ring-1 ring-border",
              )}
            >
              {i < step ? <Check className="size-2.5" /> : i + 1}
            </span>
            {s}
          </button>
        </div>
      ))}
    </div>
  );
}

const AUTO = "";

/**
 * The preview's encoding choices: "automatic" first, then each encoding. The preview reads only
 * the start of the file; when that is plain ASCII it says nothing about the rest, and the import
 * reads the whole file to decide. So an encoding is named next to "automatic" only when the
 * start showed one (a BOM, or other than ASCII), and none is called "detected".
 */
export function encodingChoices(spec: FileSpec, preview: Preview): { value: string; options: { value: string; label: string }[] } {
  const known = (v: string) => ENCODINGS.find((e) => e.value === v)?.label ?? v;
  const shown = (preview.bom || spec.encodingSeen) && preview.detectedEncoding;
  const auto = { value: AUTO, label: shown ? tr("transfer.encodingAutoIs", { encoding: known(shown) }) : tr("transfer.encodingAutoWholeFile") };
  const chosen = spec.encoding ?? "utf-8";
  const list = ENCODINGS.some((e) => e.value === chosen) ? ENCODINGS : [{ value: chosen, label: chosen }, ...ENCODINGS];
  return { value: spec.encodingAuto === false ? chosen : AUTO, options: [auto, ...list.map((e) => ({ value: e.value, label: e.label }))] };
}

function PreviewStep({
  spec,
  preview,
  loading,
  onSpec,
}: {
  spec: FileSpec | null;
  preview: Preview | null;
  loading: boolean;
  onSpec: (s: FileSpec) => void;
}) {
  if (!spec || !preview) {
    return (
      <div className="flex h-40 items-center justify-center text-xs text-muted-foreground">
        {loading && <Loader2 className="mr-1.5 size-3.5 animate-spin" />}
        {loading ? tr("transfer.readingFile") : tr("transfer.previewFailed")}
      </div>
    );
  }
  const text = spec.format === "csv" || spec.format === "tsv";
  const encodings = encodingChoices(spec, preview);
  const delimiter = spec.delimiter ?? ",";
  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-center gap-x-4 gap-y-2 text-xs">
        {spec.format !== "xlsx" && (
          <label className="flex items-center gap-1.5">
            <span className="text-muted-foreground">{tr("transfer.encoding")}</span>
            <select
              value={encodings.value}
              onChange={(e) => onSpec(e.target.value === AUTO ? { ...spec, encodingAuto: true } : { ...spec, encoding: e.target.value, encodingAuto: false })}
              className="h-6 rounded-md border border-input-border bg-input px-1.5 text-xs"
            >
              {encodings.options.map((e) => (
                <option key={e.value} value={e.value}>
                  {e.label}
                </option>
              ))}
            </select>
            {preview.bom && <span className="text-muted-foreground">BOM</span>}
          </label>
        )}
        {text && (
          <label className="flex items-center gap-1.5">
            <span className="text-muted-foreground">{tr("transfer.delimiter")}</span>
            <select
              value={delimiter}
              onChange={(e) => onSpec({ ...spec, delimiter: e.target.value })}
              className="h-6 rounded-md border border-input-border bg-input px-1.5 text-xs"
            >
              {[
                { v: ",", l: tr("transfer.comma") },
                { v: "\\t", l: tr("transfer.tab") },
                { v: ";", l: tr("transfer.semicolon") },
                { v: "|", l: tr("transfer.pipe") },
              ]
                .concat([",", "\\t", ";", "|"].includes(delimiter) ? [] : [{ v: delimiter, l: delimiter }])
                .map((d) => (
                  <option key={d.v} value={d.v}>
                    {d.l}
                  </option>
                ))}
            </select>
          </label>
        )}
        {text && (
          <label className="flex items-center gap-1.5">
            <span className="text-muted-foreground">{tr("transfer.quotes")}</span>
            <select
              value={spec.quote ?? '"'}
              onChange={(e) => onSpec({ ...spec, quote: e.target.value })}
              className="h-6 rounded-md border border-input-border bg-input px-1.5 text-xs"
            >
              <option value={'"'}>{tr("transfer.doubleQuote")}</option>
              <option value="'">{tr("transfer.singleQuote")}</option>
              <option value="">{tr("transfer.noQuotes")}</option>
            </select>
          </label>
        )}
        {spec.format === "xlsx" && preview.sheets.length > 0 && (
          <label className="flex items-center gap-1.5">
            <span className="text-muted-foreground">{tr("transfer.sheet")}</span>
            <select
              value={spec.sheet ?? ""}
              onChange={(e) => onSpec({ ...spec, sheet: e.target.value })}
              className="h-6 rounded-md border border-input-border bg-input px-1.5 text-xs"
            >
              {preview.sheets.map((s) => (
                <option key={s} value={s}>
                  {s}
                </option>
              ))}
            </select>
          </label>
        )}
        {(text || spec.format === "xlsx") && (
          <label className="flex items-center gap-1.5">
            <Toggle checked={spec.header} onChange={(header) => onSpec({ ...spec, header })} />
            {tr("transfer.firstRowColumnNames")}</label>
        )}
        {loading && <Loader2 className="size-3.5 animate-spin text-muted-foreground" />}
      </div>
      {preview.warnings.map((w) => (
        <Hint key={w} tone="warning">
          {w}
        </Hint>
      ))}
      {preview.docs ? (
        <DocsPreview docs={preview.docs} />
      ) : (
      <div className="max-h-[46vh] overflow-auto rounded-md border border-border">
        <table className="w-max min-w-full border-collapse text-[12px]">
          <thead className="sticky top-0 bg-muted">
            <tr>
              <th className="border-b border-border px-2 py-1 text-right font-normal text-faint-foreground">#</th>
              {preview.columns.map((c, i) => (
                <th key={i} className="border-b border-l border-border px-2 py-1 text-left font-medium whitespace-nowrap">
                  {c.name}
                  <span className="ml-1.5 text-[10.5px] font-normal text-muted-foreground">{inferredLabel(c.inferred)}</span>
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {preview.rows.map((r, ri) => (
              <tr key={ri} className="even:bg-muted/30">
                <td className="px-2 py-0.5 text-right text-faint-foreground tabular-nums">{ri + 1}</td>
                {r.map((v, ci) => (
                  <td key={ci} className="max-w-[240px] truncate border-l border-border px-2 py-0.5 whitespace-pre" title={v ?? "NULL"}>
                    {v === null ? <span className="text-faint-foreground italic">NULL</span> : v}
                  </td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      )}
      <span className="text-xs text-muted-foreground">
        {previewNote(preview.docs ?? preview)}
      </span>
    </div>
  );
}

function previewNote(p: { more: boolean; rows: unknown[]; sampledAll: boolean }): string {
  const rowsCount = formatCount(p.rows.length);
  return tr("transfer.previewNotes", {
    rowsNote: p.more ? tr("transfer.firstRowsFileHasMore", { rowsCount }) : tr("transfer.rowsTotal", { rowsCount }),
    typesNote: p.sampledAll ? tr("transfer.typesInferredAllRowsFile") : tr("transfer.typesInferred"),
  });
}

/** One cell of a document preview: `1`, `2026-01-01T00:00:00Z`, `{ 分数: 0, … }`. */
function docCell(ejson: string): string {
  try {
    return cellText(parseJson(ejson)).text;
  } catch {
    return ejson;
  }
}

/** JSON going into MongoDB: the fields as the import reads them, with their BSON types. */
function DocsPreview({ docs }: { docs: NonNullable<Preview["docs"]> }) {
  return (
    <div className="max-h-[46vh] overflow-auto rounded-md border border-border">
      <table className="w-max min-w-full border-collapse text-[12px]">
        <thead className="sticky top-0 bg-muted">
          <tr>
            <th className="border-b border-border px-2 py-1 text-right font-normal text-faint-foreground">#</th>
            {docs.columns.map((c, i) => (
              <th key={i} className="border-b border-l border-border px-2 py-1 text-left font-medium whitespace-nowrap">
                {c.name}
                <span className="ml-1.5 text-[10.5px] font-normal text-muted-foreground">{bsonLabel(c.bson)}</span>
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {docs.rows.map((r, ri) => (
            <tr key={ri} className="even:bg-muted/30">
              <td className="px-2 py-0.5 text-right text-faint-foreground tabular-nums">{ri + 1}</td>
              {r.map((v, ci) => {
                const text = v === null ? null : docCell(v);
                return (
                  <td key={ci} className="max-w-[240px] truncate border-l border-border px-2 py-0.5 whitespace-pre" title={text ?? undefined}>
                    {text === null ? <span className="text-faint-foreground">—</span> : text}
                  </td>
                );
              })}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function MappingTable(props: {
  preview: Preview;
  mongo: boolean;
  newTable: boolean;
  targetCols: ColumnInfo[] | null;
  mapTo: string[];
  setMapTo: (m: string[]) => void;
  newCols: NewCol[];
  setNewCols: (c: NewCol[]) => void;
  kinds: FieldKind[];
  setKinds: (k: FieldKind[]) => void;
  dup: Set<string>;
}) {
  const { preview, mongo, newTable, targetCols, mapTo, setMapTo, newCols, setNewCols, kinds, setKinds, dup } = props;
  const sample = (i: number) =>
    preview.rows
      .map((r) => r[i])
      .filter((v): v is string => v !== null && v !== "")
      .slice(0, 3)
      .join(" · ");
  const setAt = <T,>(arr: T[], i: number, v: T) => arr.map((x, j) => (j === i ? v : x));
  return (
    <div className="max-h-[44vh] overflow-auto rounded-md border border-border">
      <table className="w-full border-collapse text-[12px]">
        <thead className="sticky top-0 z-[1] bg-muted text-left">
          <tr>
            <th className="w-8 border-b border-border px-2 py-1" />
            <th className="border-b border-border px-2 py-1 font-medium">{tr("transfer.fileColumn")}</th>
            <th className="w-6 border-b border-border" />
            <th className="border-b border-border px-2 py-1 font-medium">{mongo ? tr("transfer.field") : newTable ? tr("transfer.newTableColumn") : tr("transfer.tableColumn")}</th>
            {(newTable || mongo) && <th className="border-b border-border px-2 py-1 font-medium">{tr("common.type")}</th>}
            {newTable && <th className="border-b border-border px-2 py-1 font-medium">{tr("transfer.primaryKey")}</th>}
          </tr>
        </thead>
        <tbody>
          {preview.columns.map((c, i) => {
            const on = mapTo[i] !== SKIP;
            const name = newTable ? newCols[i]?.name : mapTo[i];
            return (
              <tr key={i} className={cn("border-b border-border last:border-b-0", !on && "opacity-55")}>
                <td className="px-2 py-1 text-center">
                  <input
                    type="checkbox"
                    className="accent-primary"
                    checked={on}
                    title={on ? tr("transfer.skipColumn") : tr("transfer.importColumn")}
                    onChange={(e) =>
                      setMapTo(
                        setAt(
                          mapTo,
                          i,
                          e.target.checked
                            ? newTable || mongo
                              ? c.name
                              : (targetCols?.find((t) => t.name.toLowerCase() === c.name.toLowerCase())?.name ?? targetCols?.[0]?.name ?? SKIP)
                            : SKIP,
                        ),
                      )
                    }
                  />
                </td>
                <td className="max-w-[260px] px-2 py-1">
                  <div className="truncate font-medium">{c.name}</div>
                  <div className="truncate text-[11px] text-muted-foreground">
                    {inferredLabel(c.inferred)}
                    {sample(i) && ` · ${sample(i)}`}
                  </div>
                </td>
                <td className="text-center text-muted-foreground">→</td>
                <td className="px-2 py-1">
                  {newTable || mongo ? (
                    <Input
                      value={newTable ? (newCols[i]?.name ?? "") : mapTo[i] === SKIP ? "" : mapTo[i]}
                      disabled={!on}
                      onChange={(e) =>
                        newTable
                          ? setNewCols(setAt(newCols, i, { ...newCols[i], name: e.target.value }))
                          : setMapTo(setAt(mapTo, i, e.target.value))
                      }
                      className={cn("h-6 w-44 font-mono text-xs", on && name && dup.has(name) && "border-destructive")}
                    />
                  ) : (
                    <select
                      value={mapTo[i]}
                      onChange={(e) => setMapTo(setAt(mapTo, i, e.target.value))}
                      className={cn(
                        "h-6 w-52 rounded-md border border-input-border bg-input px-1.5 font-mono text-xs",
                        on && dup.has(mapTo[i]) && "border-destructive",
                      )}
                    >
                      <option value={SKIP}>{tr("transfer.skipped")}</option>
                      {(targetCols ?? []).map((t) => (
                        <option key={t.name} value={t.name}>
                          {t.name} · {t.typeName}
                          {t.primaryKey ? tr("transfer.primaryKeyInline") : ""}
                        </option>
                      ))}
                    </select>
                  )}
                </td>
                {newTable && (
                  <td className="px-2 py-1">
                    <Input
                      value={newCols[i]?.type ?? ""}
                      disabled={!on}
                      onChange={(e) => setNewCols(setAt(newCols, i, { ...newCols[i], type: e.target.value }))}
                      className="h-6 w-40 font-mono text-xs"
                    />
                  </td>
                )}
                {mongo && (
                  <td className="px-2 py-1">
                    <select
                      value={kinds[i] ?? "auto"}
                      disabled={!on}
                      onChange={(e) => setKinds(setAt(kinds, i, e.target.value as FieldKind))}
                      className="h-6 rounded-md border border-input-border bg-input px-1.5 text-xs"
                    >
                      {FIELD_KINDS.map((k) => (
                        <option key={k.value} value={k.value}>
                          {k.label}
                        </option>
                      ))}
                    </select>
                  </td>
                )}
                {newTable && (
                  <td className="px-2 py-1 text-center">
                    <input
                      type="checkbox"
                      className="accent-primary"
                      disabled={!on}
                      checked={newCols[i]?.pk ?? false}
                      onChange={(e) => setNewCols(setAt(newCols, i, { ...newCols[i], pk: e.target.checked }))}
                    />
                  </td>
                )}
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

function ModeOption<T extends string>({
  value,
  current,
  onPick,
  title,
  text,
  disabled,
  danger,
}: {
  value: T;
  current: T;
  onPick: (v: T) => void;
  title: string;
  text: string;
  disabled?: boolean;
  danger?: boolean;
}) {
  const on = value === current;
  return (
    <button
      type="button"
      disabled={disabled}
      onClick={() => onPick(value)}
      className={cn(
        "flex items-start gap-2.5 rounded-lg border px-3 py-2 text-left disabled:opacity-45",
        on ? (danger ? "border-destructive bg-destructive/5" : "border-primary bg-primary/5") : "border-border hover:bg-hover",
      )}
    >
      <span
        className={cn(
          "mt-0.5 flex size-3.5 shrink-0 items-center justify-center rounded-full border",
          on ? (danger ? "border-destructive" : "border-primary") : "border-input-border",
        )}
      >
        {on && <span className={cn("size-1.5 rounded-full", danger ? "bg-destructive" : "bg-primary")} />}
      </span>
      <span className="min-w-0">
        <span className={cn("block text-[13px] font-medium", danger && on && "text-destructive")}>{title}</span>
        <span className="block text-[12px] text-muted-foreground">{text}</span>
      </span>
    </button>
  );
}
