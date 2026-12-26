// 生成测试数据 for MySQL / PostgreSQL / SQLite tables: tables and row counts on the left, the
// chosen table's columns and their generators on the right, options and the preview below.
import { seenOf } from "@/lib/place";
import { Eye, Loader2, Sparkles } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";

import { Hint, Segmented } from "@/components/connection/formBits";
import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import { DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { api } from "@/lib/api";
import {
  type ColumnPlan,
  type ColumnState,
  type Commit,
  clampRatio,
  columnSpecs,
  columnTags,
  datagenApi,
  datagenBlocked,
  defaultGen,
  formatRows,
  GEN_LABELS,
  type Gen,
  type GenKind,
  genChoices,
  genProblem,
  initialColumns,
  type Locale,
  MAX_ROWS,
  type OnError,
  parseCount,
  parseSeed,
  prefsPlace,
  type PreviewTable,
  randomSeed,
  type SavedTable,
  type SqlRequest,
  type TablePlan,
  totals,
} from "@/lib/datagen";
import type { DbError, TableRef } from "@/lib/types";
import { cn } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { type DatagenTarget, useTransfers } from "@/stores/transfers";

import { LocalePicker, numClass, PreviewGrid, ProdBanner, refreshAfter, SeedField, selectClass } from "./shared";
import { tr } from "@/i18n";

type SqlTarget = Extract<DatagenTarget, { kind: "sql" }>;

interface Options {
  locale: Locale;
  commit: Commit;
  onError: OnError;
  batchSize: number;
}
const OPTIONS_PLACE = "\u001foptions";
const DEFAULT_ROWS = "1000";

export function SqlDatagen({ target, onClose }: { target: SqlTarget; onClose: () => void }) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === target.connId));
  const blocked = datagenBlocked(cfg);
  const ref = (name: string): TableRef => ({ database: target.database, schema: target.schema, name });
  const where = target.schema ? `${target.database} · ${target.schema}` : target.database;

  const [tables, setTables] = useState<string[] | null>(null);
  const [filter, setFilter] = useState("");
  const [checked, setChecked] = useState<string[]>(target.tables);
  const [counts, setCounts] = useState<Record<string, string>>({});
  const [plans, setPlans] = useState<Record<string, TablePlan>>({});
  const [cols, setCols] = useState<Record<string, ColumnState[]>>({});
  const [active, setActive] = useState<string | null>(target.tables[0] ?? null);
  const [loadError, setLoadError] = useState<DbError | null>(null);
  const [opts, setOpts] = useState<Options>({ locale: "zh", commit: "all", onError: "stop", batchSize: 1000 });
  const [seed, setSeed] = useState(() => String(randomSeed()));
  const [preview, setPreview] = useState<PreviewTable[] | null>(null);
  const [previewing, setPreviewing] = useState(false);
  const [previewError, setPreviewError] = useState<DbError | null>(null);
  const [previewTab, setPreviewTab] = useState<string | null>(null);
  const loading = useRef(new Set<string>());

  // Tables of the database / schema, and the remembered options.
  useEffect(() => {
    if (blocked) return;
    api.listTables(target.connId, target.database, target.schema).then(
      (list) => setTables(list.filter((t) => t.kind === "table").map((t) => t.name)),
      (e) => setLoadError(e as DbError),
    );
    datagenApi.prefsGet<Options>(target.connId, OPTIONS_PLACE).then(
      (o) => o && setOpts((cur) => ({ ...cur, ...o })),
      () => {},
    );
  }, [target, blocked]);

  // Plans (columns, suggested generators) of newly checked tables, with their remembered settings.
  useEffect(() => {
    if (blocked) return;
    const missing = checked.filter((n) => !plans[n] && !loading.current.has(n));
    if (missing.length === 0) return;
    missing.forEach((n) => loading.current.add(n));
    void (async () => {
      try {
        const got = await datagenApi.plan(target.connId, target.database, missing.map(ref), opts.locale);
        const saved = await Promise.all(
          got.map((p) => datagenApi.prefsGet<SavedTable>(target.connId, prefsPlace(p.table)).catch(() => null)),
        );
        setPlans((cur) => ({ ...cur, ...Object.fromEntries(got.map((p) => [p.table.name, p])) }));
        setCols((cur) => ({ ...cur, ...Object.fromEntries(got.map((p, i) => [p.table.name, initialColumns(p, saved[i])])) }));
        setCounts((cur) => ({
          ...cur,
          ...Object.fromEntries(got.map((p, i) => [p.table.name, cur[p.table.name] ?? String(saved[i]?.rows ?? DEFAULT_ROWS)])),
        }));
      } catch (e) {
        setLoadError(e as DbError);
      } finally {
        missing.forEach((n) => loading.current.delete(n));
      }
    })();
  }, [checked, blocked]);

  const shown = useMemo(
    () => (tables ?? []).filter((t) => t.toLowerCase().includes(filter.trim().toLowerCase())),
    [tables, filter],
  );
  const rowsOf = (n: string) => parseCount(counts[n] ?? DEFAULT_ROWS) ?? 0;
  const { total, suggestBatch } = totals(checked.map(rowsOf));
  const problems = checked.flatMap((n) =>
    (cols[n] ?? []).flatMap((c, i) => {
      const p = plans[n]?.columns[i];
      const msg = p ? genProblem(c.gen, p) : null;
      return msg ? [tr("datagen.numberedProblem", { n, name: c.name, msg })] : [];
    }),
  );
  const ready = checked.length > 0 && checked.every((n) => plans[n] && cols[n]);
  const overLimit = total > MAX_ROWS;
  const seedValue = parseSeed(seed);

  const toggle = (name: string, on: boolean) => {
    setChecked((cur) => (on ? [...cur.filter((x) => x !== name), name] : cur.filter((x) => x !== name)));
    if (on) setActive(name);
    else if (active === name) setActive(checked.find((x) => x !== name) ?? null);
    setPreview(null);
  };
  const setColumn = (table: string, i: number, patch: Partial<ColumnState>) => {
    setCols((cur) => ({ ...cur, [table]: cur[table].map((c, j) => (j === i ? { ...c, ...patch } : c)) }));
    setPreview(null);
  };

  const request = (): SqlRequest => ({
    tables: checked.map((n) => ({ table: ref(n), rows: rowsOf(n), columns: columnSpecs(plans[n], cols[n]) })),
    locale: opts.locale,
    seed: seedValue,
    commit: opts.commit,
    onError: opts.onError,
    batchSize: opts.batchSize,
  });

  const remember = () => {
    void datagenApi.prefsSave(target.connId, OPTIONS_PLACE, opts).catch(() => {});
    for (const n of checked) {
      // Only the columns the user changed: the rest keep following the suggestion.
      const saved: SavedTable = { rows: rowsOf(n), columns: columnSpecs(plans[n], cols[n]) };
      void datagenApi.prefsSave(target.connId, prefsPlace(ref(n)), saved).catch(() => {});
    }
  };

  const runPreview = async () => {
    setPreviewing(true);
    setPreviewError(null);
    try {
      const r = await datagenApi.preview(target.connId, target.database, request());
      setPreview(r);
      setPreviewTab((cur) => (cur && r.some((p) => p.table.name === cur) ? cur : (r.find((p) => p.error)?.table.name ?? r[0]?.table.name ?? null)));
      remember();
    } catch (e) {
      setPreviewError(e as DbError);
    } finally {
      setPreviewing(false);
    }
  };

  const start = async () => {
    const req = request();
    const lines = req.tables.map((t) => tr("datagen.rows", { name: t.table.name, rows: formatRows(t.rows) }));
    const ok = await confirmAction({
      title: tr("datagen.generateTestData"),
      message: tr("datagen.insertRowsIntoTables", { where, tablesCount: req.tables.length, total: formatRows(total), txNote: opts.commit === "all" ? tr("datagen.allOneTransactionEverythingRolls") : tr("datagen.committingEachBatchCommittedBatches") }),
      detail: tr("datagen.linesSeed", { lines: lines.join("\n"), seed }),
      confirmLabel: tr("datagen.startGenerating"),
    });
    if (!ok) return;
    remember();
    const names = req.tables.map((t) => t.table.name);
    void useTransfers.getState().start(
      {
        kind: "datagen",
        title: tr("datagen.generateTestDataTablestotal", { tablesTotal: names.length > 3 ? tr("datagen.tablesTotal", { names: names.slice(0, 3).join(tr("common.listSep")), namesCount: names.length }) : names.join(tr("common.listSep")) }),
        connId: target.connId,
        path: "",
        cancelNote: opts.commit === "all" ? tr("datagen.rolledBackTablesDidntChange") : tr("datagen.batchesKeptNote", { rows: "{rows}" }),
      },
      () => datagenApi.start(target.connId, seenOf(target.from), target.database, req),
      () => refreshAfter(target.connId, target.database, target.schema, names),
    );
    onClose();
  };

  const plan = active ? plans[active] : undefined;
  const activeCols = active ? cols[active] : undefined;
  const pv = preview?.find((p) => p.table.name === previewTab) ?? null;

  return (
    <DialogContent
      className={cn("flex max-w-[1080px] flex-col", !blocked && "h-[min(760px,92vh)]")}
      onOpenAutoFocus={(e) => e.preventDefault()}
    >
      <DialogHeader>
        <DialogTitle>{tr("datagen.generateTestData")}</DialogTitle>
        <DialogDescription>
          {tr("datagen.oneGeneratorPerColumnUnique", { name: cfg?.name, where })}</DialogDescription>
      </DialogHeader>
      {blocked && <ProdBanner reason={blocked} />}
      {!blocked && (
        <div className="flex min-h-0 flex-1 flex-col gap-3 px-5 pb-3 text-[13px]">
          <div className="flex min-h-0 flex-1 gap-3">
            {/* Tables */}
            <div className="flex w-[230px] shrink-0 flex-col gap-1.5">
              <Input value={filter} onChange={(e) => setFilter(e.target.value)} placeholder={tr("transfer.filterTableNames")} className="h-6 text-xs" />
              <div className="min-h-0 flex-1 overflow-auto rounded-md border border-border bg-input py-1">
                {tables === null ? (
                  <div className="flex h-full items-center justify-center text-xs text-muted-foreground">
                    <Loader2 className="mr-1.5 size-3.5 animate-spin" />
                    {tr("transfer.readingTables")}</div>
                ) : (
                  shown.map((t) => {
                    const on = checked.includes(t);
                    return (
                      <div
                        key={t}
                        className={cn("flex h-6 items-center gap-1.5 px-2 hover:bg-hover", active === t && on && "bg-selection")}
                        onClick={() => on && setActive(t)}
                      >
                        <input
                          type="checkbox"
                          className="accent-primary"
                          checked={on}
                          aria-label={tr("datagen.generateWhat", { t })}
                          onChange={(e) => toggle(t, e.target.checked)}
                        />
                        <span className="min-w-0 flex-1 truncate font-mono text-[12px]">{t}</span>
                        {on && (
                          <Input
                            value={counts[t] ?? DEFAULT_ROWS}
                            onChange={(e) => {
                              setCounts((c) => ({ ...c, [t]: e.target.value }));
                              setPreview(null);
                            }}
                            onClick={(e) => e.stopPropagation()}
                            className={cn(numClass, "h-5 w-[72px]", parseCount(counts[t] ?? DEFAULT_ROWS) === null && "border-destructive")}
                            aria-label={tr("datagen.rowCount", { t })}
                            title={tr("datagen.rowsUp10Million")}
                          />
                        )}
                      </div>
                    );
                  })
                )}
              </div>
              <span className="text-[11.5px] text-muted-foreground">
                {tr("datagen.tablesSelectedRowsTotal", { checkedCount: checked.length, total: formatRows(total), orderNote: checked.length > 1 && tr("datagen.referencedTablesGeneratedFirstFollow") })}
              </span>
            </div>

            {/* Columns of the active table */}
            <div className="flex min-w-0 flex-1 flex-col gap-1.5">
              {!active || !checked.includes(active) ? (
                <div className="flex flex-1 items-center justify-center rounded-md border border-dashed border-border text-xs text-muted-foreground">
                  {tr("datagen.checkTablesGenerateDataLeft")}</div>
              ) : !plan || !activeCols ? (
                <div className="flex flex-1 items-center justify-center text-xs text-muted-foreground">
                  <Loader2 className="mr-1.5 size-3.5 animate-spin" />
                  {tr("datagen.readingStructure", { active })}</div>
              ) : (
                <>
                  <div className="flex items-baseline gap-2 text-xs text-muted-foreground">
                    <span className="font-mono text-[12.5px] text-foreground">{active}</span>
                    {plan.rows !== null && <span>{tr("datagen.aboutRowsNow", { rows: formatRows(plan.rows) })}</span>}
                    {plan.references.length > 0 && <span>{tr("datagen.references", { references: plan.references.join(tr("common.listSep")) })}</span>}
                  </div>
                  <div className="min-h-0 flex-1 overflow-auto rounded-md border border-border">
                    {plan.columns.map((col, i) => (
                      <ColumnRow
                        key={`${active}\u001f${col.name}`}
                        col={col}
                        state={activeCols[i]}
                        onChange={(p) => setColumn(active, i, p)}
                      />
                    ))}
                  </div>
                </>
              )}
            </div>
          </div>

          {/* Options */}
          <div className="flex flex-wrap items-center gap-x-4 gap-y-2 text-xs">
            <label className="flex items-center gap-1.5">
              {tr("datagen.language")}<LocalePicker value={opts.locale} onChange={(locale) => (setOpts({ ...opts, locale }), setPreview(null))} />
            </label>
            <label className="flex items-center gap-1.5">
              {tr("datagen.seedLabel")}<SeedField value={seed} onChange={(s) => (setSeed(s), setPreview(null))} />
            </label>
            <label className="flex items-center gap-1.5">
              {tr("tabs.commit")}<Segmented
                small
                value={opts.commit}
                onChange={(commit) => setOpts({ ...opts, commit })}
                options={[
                  { value: "all", label: tr("datagen.oneTransaction"), title: tr("datagen.allOne") },
                  { value: "batch", label: tr("datagen.perBatchLabel"), title: tr("datagen.commitOncePerBatchCommitted") },
                ]}
              />
            </label>
            <label className="flex items-center gap-1.5">
              {tr("transfer.onErrorLabel")}<Segmented
                small
                value={opts.onError}
                onChange={(onError) => setOpts({ ...opts, onError })}
                options={[
                  { value: "stop", label: tr("tabs.stop") },
                  { value: "skip", label: tr("datagen.skipRow") },
                ]}
              />
            </label>
            <label className="flex items-center gap-1.5">
              {tr("datagen.perBatch")}<Input
                value={opts.batchSize}
                onChange={(e) => setOpts({ ...opts, batchSize: Math.max(1, Math.min(100_000, Number(e.target.value.replace(/\D/g, "")) || 1)) })}
                className={cn(numClass, "w-16")}
                aria-label={tr("datagen.rowsPerBatch")}
              />
              {tr("explain.rowsUnit")}</label>
          </div>
          {opts.commit === "all" && suggestBatch && (
            <Hint tone="warning">
              {tr("datagen.rowsTotalOneTransactionWould", { total: formatRows(total) })}</Hint>
          )}
          {overLimit && <Hint tone="danger">{tr("datagen.up10MillionRowsTime")}</Hint>}
          {problems.length > 0 && <Hint tone="danger">{problems.slice(0, 3).join(tr("common.semiSep"))}</Hint>}
          {loadError && <Hint tone="danger">{loadError.message}</Hint>}

          {/* Preview */}
          {(preview || previewError) && (
            <div className="flex h-[210px] shrink-0 flex-col rounded-md border border-border">
              {previewError ? (
                <div className="selectable p-2 text-xs text-destructive">
                  {previewError.message}
                  {previewError.hint && <div className="text-muted-foreground">{previewError.hint}</div>}
                </div>
              ) : (
                <>
                  <div className="flex items-center gap-1 border-b border-border px-1.5 py-1">
                    {preview!.map((p, i) => (
                      <button
                        key={p.table.name}
                        type="button"
                        onClick={() => setPreviewTab(p.table.name)}
                        className={cn(
                          "rounded px-2 py-0.5 font-mono text-[11.5px] hover:bg-hover",
                          previewTab === p.table.name && "bg-selection",
                          p.error && "text-destructive",
                        )}
                      >
                        {i + 1}. {p.table.name}
                      </button>
                    ))}
                    <span className="ml-auto pr-1 text-[11px] text-muted-foreground">{tr("datagen.first20RowsGeneratedOrder")}</span>
                  </div>
                  {pv?.error ? (
                    <div className="selectable p-2 text-xs text-destructive">
                      {pv.error.message}
                      {pv.error.hint && <div className="text-muted-foreground">{pv.error.hint}</div>}
                    </div>
                  ) : pv ? (
                    <div className="flex min-h-0 flex-1 flex-col">
                      <div className="min-h-0 flex-1">
                        <PreviewGrid columns={pv.columns} rows={pv.rows} />
                      </div>
                      {pv.notes.length > 0 && (
                        <div className="border-t border-border px-2 py-1 text-[11px] text-muted-foreground">{pv.notes.join(tr("common.semiSep"))}</div>
                      )}
                    </div>
                  ) : null}
                </>
              )}
            </div>
          )}
        </div>
      )}
      <DialogFooter>
        <Button variant="secondary" onClick={onClose}>
          {tr("tabs.cancel")}</Button>
        <Button
          variant="secondary"
          disabled={!!blocked || !ready || problems.length > 0 || previewing || seedValue === null}
          onClick={() => void runPreview()}
        >
          {previewing ? <Loader2 className="animate-spin" /> : <Eye />}
          {tr("transfer.preview")}</Button>
        <Button
          disabled={!!blocked || !ready || problems.length > 0 || overLimit || total === 0 || seedValue === null}
          onClick={() => void start()}
        >
          <Sparkles />
          {tr("datagen.generate")}</Button>
      </DialogFooter>
    </DialogContent>
  );
}

function ColumnRow({ col, state, onChange }: { col: ColumnPlan; state: ColumnState; onChange: (p: Partial<ColumnState>) => void }) {
  const choices = genChoices(col);
  const g = state.gen;
  const problem = genProblem(g, col);
  const showNull = col.nullable && !["skip", "default", "null"].includes(g.kind);
  return (
    <div className="grid grid-cols-[minmax(150px,1.1fr)_150px_minmax(0,1.6fr)_64px] items-center gap-2 border-b border-border/60 px-2 py-1 last:border-b-0">
      <div className="min-w-0" title={[col.typeText, col.check && `CHECK ${col.check}`, col.default !== null && tr("datagen.default", { default: col.default })].filter(Boolean).join("\n")}>
        <div className="truncate font-mono text-[12px]">{col.name}</div>
        <div className="truncate text-[10.5px] text-muted-foreground">
          {[col.typeText, ...columnTags(col)].join(" · ")}
        </div>
      </div>
      <select
        className={selectClass}
        value={g.kind}
        aria-label={tr("datagen.generator", { name: col.name })}
        onChange={(e) => onChange({ gen: defaultGen(e.target.value as GenKind, col) })}
      >
        {choices.map((grp) =>
          grp.group ? (
            <optgroup key={grp.group} label={grp.group}>
              {grp.kinds.map((k) => (
                <option key={k} value={k}>
                  {GEN_LABELS[k]}
                </option>
              ))}
            </optgroup>
          ) : (
            grp.kinds.map((k) => (
              <option key={k} value={k}>
                {GEN_LABELS[k]}
              </option>
            ))
          ),
        )}
        {!choices.some((grp) => grp.kinds.includes(g.kind)) && <option value={g.kind}>{GEN_LABELS[g.kind]}</option>}
      </select>
      <div className="flex min-w-0 items-center gap-1">
        <GenParams gen={g} col={col} onChange={(gen) => onChange({ gen })} />
        {problem && <span className="shrink-0 text-[11px] text-destructive">{problem}</span>}
      </div>
      <div className="flex items-center justify-end gap-0.5">
        {showNull && (
          <>
            <Input
              value={Math.round(state.nullRatio * 100)}
              onChange={(e) => onChange({ nullRatio: clampRatio(Number(e.target.value.replace(/\D/g, "")) / 100) })}
              className={cn(numClass, "w-9")}
              aria-label={tr("datagen.nullRatio", { name: col.name })}
              title={tr("datagen.nullRatioLabel")}
            />
            <span className="text-[11px] text-muted-foreground">%</span>
          </>
        )}
      </div>
    </div>
  );
}

function num(v: string) {
  return v.trim() === "" || v.trim() === "-" ? NaN : Number(v);
}

function NumField({ value, onChange, label, w = "w-20" }: { value: number | null | undefined; onChange: (n: number) => void; label: string; w?: string }) {
  const [text, setText] = useState(value === null || value === undefined || Number.isNaN(value) ? "" : String(value));
  return (
    <Input
      value={text}
      onChange={(e) => {
        setText(e.target.value);
        onChange(num(e.target.value));
      }}
      className={cn(numClass, w)}
      aria-label={label}
      placeholder={label}
    />
  );
}

function GenParams({ gen, col, onChange }: { gen: Gen; col: ColumnPlan; onChange: (g: Gen) => void }) {
  const muted = (s: string) => <span className="truncate text-[11.5px] text-muted-foreground">{s}</span>;
  // Remount the fields when the generator changes (their text state starts from the value).
  const k = gen.kind;
  switch (gen.kind) {
    case "fixed":
      return <Input key={k} value={gen.value} onChange={(e) => onChange({ ...gen, value: e.target.value })} className="h-6 text-xs" aria-label={tr("datagen.fixedValue")} />;
    case "sequence":
      return (
        <span key={k} className="flex items-center gap-1 text-[11.5px] text-muted-foreground">
          {tr("datagen.from")}<NumField value={gen.start ?? null} label={tr("tabs.auto")} onChange={(n) => onChange({ ...gen, start: Number.isNaN(n) ? null : n })} />
          {tr("datagen.step")}<NumField value={gen.step} label={tr("datagen.step")} w="w-12" onChange={(n) => onChange({ ...gen, step: Number.isNaN(n) ? 1 : n })} />
        </span>
      );
    case "int":
    case "decimal":
      return (
        <span key={k} className="flex items-center gap-1 text-[11.5px] text-muted-foreground">
          <NumField value={gen.min} label={tr("chart.min")} onChange={(n) => onChange({ ...gen, min: n })} />~
          <NumField value={gen.max} label={tr("chart.max")} onChange={(n) => onChange({ ...gen, max: n })} />
          {gen.kind === "decimal" && (
            <>
              {tr("datagen.decimals")}<NumField
                value={gen.scale ?? col.target.scale ?? null}
                label={tr("datagen.places")}
                w="w-10"
                onChange={(n) => onChange({ ...gen, scale: Number.isNaN(n) ? null : Math.max(0, Math.min(12, Math.round(n))) })}
              />
              {tr("datagen.places")}</>
          )}
        </span>
      );
    case "bool":
      return (
        <span key={k} className="flex items-center gap-1 text-[11.5px] text-muted-foreground">
          {tr("datagen.true")}<NumField value={Math.round(gen.ratio * 100)} label="%" w="w-12" onChange={(n) => onChange({ ...gen, ratio: clampRatio(n / 100) })} />%
        </span>
      );
    case "dateTime":
      return (
        <span key={k} className="flex min-w-0 items-center gap-1 text-[11.5px] text-muted-foreground">
          <Input value={gen.min} onChange={(e) => onChange({ ...gen, min: e.target.value })} className="h-6 w-[130px] px-1.5 font-mono text-[11.5px]" aria-label={tr("datagen.startTime")} />~
          <Input value={gen.max} onChange={(e) => onChange({ ...gen, max: e.target.value })} className="h-6 w-[130px] px-1.5 font-mono text-[11.5px]" aria-label={tr("datagen.endTime")} />
        </span>
      );
    case "choice":
      return (
        <ChoiceField key={k} values={gen.values} onChange={(values) => onChange({ ...gen, values })} />
      );
    case "text":
    case "bytes":
      return (
        <span key={k} className="flex items-center gap-1 text-[11.5px] text-muted-foreground">
          <NumField value={gen.min} label={tr("datagen.shortest")} w="w-12" onChange={(n) => onChange({ ...gen, min: Math.max(0, Math.round(n)) })} />~
          <NumField value={gen.max} label={tr("datagen.longest")} w="w-12" onChange={(n) => onChange({ ...gen, max: Math.max(0, Math.round(n)) })} />
          {gen.kind === "text" ? tr("datagen.characters") : tr("redis.bytes")}
          {gen.kind === "text" && col.target.maxLen !== null && tr("datagen.columnMax", { maxLen: col.target.maxLen })}
        </span>
      );
    case "foreign":
      return muted(tr("datagen.randomExistingValues", { references: col.references }));
    case "skip":
      return muted(col.auto ? tr("datagen.generatedDatabase", { auto: col.auto }) : tr("datagen.columnIsntInserted"));
    case "default":
      return muted(tr("datagen.default", { default: col.default }));
    case "json":
      return muted(tr("datagen.simpleObjectEG"));
    case "null":
      return muted(tr("datagen.allNULL"));
    default:
      return muted(col.unique || col.primaryKey ? tr("datagen.distinct") : "");
  }
}

function ChoiceField({ values, onChange }: { values: string[]; onChange: (v: string[]) => void }) {
  const [text, setText] = useState(values.join(" | "));
  return (
    <Input
      value={text}
      onChange={(e) => {
        setText(e.target.value);
        onChange(
          e.target.value
            .split("|")
            .map((s) => s.trim())
            .filter((s) => s !== ""),
        );
      }}
      className="h-6 font-mono text-[11.5px]"
      aria-label={tr("datagen.possibleValuesSeparated")}
      title={tr("datagen.possibleValuesSeparated")}
    />
  );
}
