// The 说明 page of one table, collection or Redis key pattern (1.8.0): the table's own words,
// each column's meaning / unit / value meanings / remark, the sensitive mark (the same list
// AI agents use), facts collected from the data, virtual relations and related terms.
// Shown in the table tab, the designer and the 库的说明 page; loaded on demand.
import { listen } from "@tauri-apps/api/event";
import { AlertTriangle, BookOpen, ChevronDown, ChevronRight, Link2, Loader2, Plus, RefreshCw, Save, Shield, ShieldCheck, Sparkles, Trash2, Undo2, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { Button } from "@/components/ui/button";
import { confirmAction } from "@/components/ui/confirm";
import {
  agoText,
  type ColumnFacts,
  type ColumnNote,
  columnNoted,
  enumHints,
  type FactsEvent,
  notesApi,
  ratioText,
  type TableNote,
  type TableView,
  type TargetKind,
  unlabeledValues,
  valueDraft,
  type ValueNote,
} from "@/lib/notes";
import type { DbError } from "@/lib/types";
import { cn, formatCount, uid } from "@/lib/utils";
import { useConnections } from "@/stores/connections";
import { useNotes } from "@/stores/notes";
import { useLocalDraft } from "@/lib/localDrafts";
import { cmd } from "@/lib/keys";
import { tr } from "@/i18n";

export interface NotesTarget {
  connId: string;
  database: string;
  schema: string | null;
  name: string;
  kind: TargetKind;
}

interface Props extends NotesTarget {
  /** Columns known from the table itself (order and types), before facts are collected. */
  columns?: { name: string; type: string }[];
  className?: string;
  /** Unsaved notes in the page (the tab asks before closing). */
  onDirty?: (dirty: boolean) => void;
}

const EMPTY: TableNote = { name: "", columns: [] };

function same(a: TableNote, b: TableNote) {
  return JSON.stringify(norm(a)) === JSON.stringify(norm(b));
}

function norm(n: TableNote) {
  return {
    text: (n.text ?? "").trim(),
    columns: (n.columns ?? [])
      .map((c) => ({
        name: c.name,
        meaning: (c.meaning ?? "").trim(),
        unit: (c.unit ?? "").trim(),
        remark: (c.remark ?? "").trim(),
        values: (c.values ?? []).filter((v) => v.value.trim() || v.label.trim()).map((v) => [v.value.trim(), v.label.trim()]),
      }))
      .filter((c) => c.meaning || c.unit || c.remark || c.values.length)
      .sort((a, b) => a.name.localeCompare(b.name)),
  };
}

export default function TableNotesPanel({ connId, database, schema, name, kind, columns, className, onDirty }: Props) {
  const cfg = useConnections((s) => s.configs.find((c) => c.id === connId));
  const version = useNotes((s) => s.version);
  const [view, setView] = useState<TableView | null>(null);
  const [error, setError] = useState<DbError | null>(null);
  const [draft, setDraft] = useState<TableNote>(EMPTY);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [aiState, setAiState] = useState<{ busy: boolean; text: string | null; error: boolean }>({ busy: false, text: null, error: false });
  const aiRequest = useRef<string | null>(null);
  const [open, setOpen] = useState<Record<string, boolean>>({});
  const [job, setJob] = useState<{ id: string; done: number; total: number } | null>(null);
  const [factsError, setFactsError] = useState<string | null>(null);
  const baseRef = useRef<TableNote>(EMPTY);
  const dirty = !!view && !same(draft, baseRef.current);
  const dirtyRef = useRef(dirty);
  dirtyRef.current = dirty;

  const load = useCallback(async () => {
    try {
      const v = await notesApi.table(connId, database, schema, name, kind);
      setView(v);
      setError(null);
      baseRef.current = v.note;
      // Someone else (an accepted proposal, an import) changed the notes: take them unless
      // the owner is in the middle of editing.
      if (!dirtyRef.current) setDraft(v.note);
    } catch (e) {
      setError(e as DbError);
    }
  }, [connId, database, schema, name, kind]);

  useEffect(() => {
    void load();
  }, [load, version]);

  useEffect(() => onDirty?.(dirty), [dirty, onDirty]);
  useLocalDraft(dirty, tr("notes.draftLabel", { name }));

  // Facts progress for the job this page started.
  useEffect(() => {
    if (!job) return;
    const un = listen<FactsEvent>("notes-facts", (e) => {
      const p = e.payload;
      if (p.job !== job.id) return;
      if (p.finished) {
        setJob(null);
        if (p.error) setFactsError(p.error.message);
        else if (p.cancelled) setFactsError(tr("notes.canceled"));
        void load();
      } else setJob({ id: job.id, done: p.done, total: p.total });
    });
    return () => void un.then((f) => f());
  }, [job?.id, load]); // eslint-disable-line react-hooks/exhaustive-deps

  const facts = view?.facts ?? null;
  const sensitive = useMemo(() => new Set((view?.sensitive ?? []).map((s) => s.toLowerCase())), [view]);
  const isSensitive = (col: string) => sensitive.has(col.toLowerCase());

  // Column list: the table's own order, then facts, then names only in the notes.
  const rows = useMemo(() => {
    const out: { name: string; type: string; facts?: ColumnFacts }[] = [];
    const seen = new Set<string>();
    const fact = (n: string) => facts?.columns.find((c) => c.name === n);
    for (const c of columns ?? []) {
      seen.add(c.name);
      out.push({ name: c.name, type: c.type, facts: fact(c.name) });
    }
    for (const c of facts?.columns ?? []) {
      if (seen.has(c.name)) continue;
      seen.add(c.name);
      out.push({ name: c.name, type: c.dataType, facts: c });
    }
    for (const c of draft.columns ?? []) {
      if (seen.has(c.name)) continue;
      seen.add(c.name);
      out.push({ name: c.name, type: "" });
    }
    return out;
  }, [columns, facts, draft.columns]);

  const hints = useMemo(() => enumHints(facts, draft, view?.sensitive), [facts, draft, view]);

  const colNote = (col: string): ColumnNote => draft.columns?.find((c) => c.name === col) ?? { name: col };
  const setCol = (col: string, patch: Partial<ColumnNote>) =>
    setDraft((d) => {
      const list = [...(d.columns ?? [])];
      const i = list.findIndex((c) => c.name === col);
      if (i >= 0) list[i] = { ...list[i], ...patch };
      else list.push({ name: col, ...patch });
      return { ...d, columns: list };
    });

  const save = async () => {
    setSaving(true);
    setSaveError(null);
    try {
      const saved = await notesApi.saveTable(connId, database, { ...draft, schema, name, kind });
      baseRef.current = saved;
      setDraft(saved);
      setView((v) => (v ? { ...v, note: saved } : v));
    } catch (e) {
      setSaveError((e as DbError).message);
    } finally {
      setSaving(false);
    }
  };

  const collect = async () => {
    setFactsError(null);
    const only: [string | null, string][] = [[schema, name]];
    try {
      const prod = cfg?.environment === "prod";
      let token: string | null = null;
      if (prod) {
        const plan = await notesApi.factsPlan(connId, database, only);
        const ok = await confirmAction({
          title: tr("notes.collectFactsTitle"),
          tone: "prod",
          message: tr("notes.productionConnectionStatementsBelowR", { sensitiveNote: plan.skippedSensitive ? tr("notes.sensitiveColumnsRecordOnlyType", { skippedSensitive: plan.skippedSensitive }) : "" }),
          items: plan.statements.map((text) => ({ text, notes: [] })),
          foldItemsAfter: 30,
          confirmLabel: tr("notes.runCollect"),
        });
        if (!ok) return;
        token = plan.token;
      }
      const id = await notesApi.factsStart(connId, database, only, prod, token);
      setJob({ id, done: 0, total: 1 });
    } catch (e) {
      setFactsError((e as DbError).message);
    }
  };

  const toggleSensitive = async (col: string) => {
    const on = !isSensitive(col);
    let includeBroader = false;
    try {
      if (on === false) {
        // Marks wider than this database / schema (`users.email` everywhere) go only when
        // the owner sees where else they apply.
        const marks = await notesApi.sensitiveMarks(connId, database, schema, name, col);
        const wider = marks.filter((m) => !m.exact);
        includeBroader = wider.length > 0;
        const ok = await confirmAction({
          title: tr("notes.unmarkSensitive"),
          message: wider.length
            ? tr("notes.protectedBroaderMarkRemovingAlso", { col })
            : tr("notes.afterUnmarkingAIAgentRead", { col }),
          items: wider.length ? marks.map((m) => ({ text: m.label, notes: m.exact ? [] : [tr("notes.broaderThanHere")] })) : undefined,
          confirmLabel: wider.length ? tr("notes.removeTheseMarks", { marksCount: marks.length }) : tr("notes.unmark"),
          tone: "danger",
        });
        if (!ok) return;
      }
      await notesApi.setSensitive(connId, database, schema, name, col, on, includeBroader);
      await load();
    } catch (e) {
      setSaveError((e as DbError).message);
    }
  };

  if (error) {
    return (
      <div className={cn("flex h-full items-center justify-center p-6 text-xs text-destructive", className)}>
        <AlertTriangle className="mr-1.5 size-3.5" />
        {error.message}
      </div>
    );
  }
  if (!view) {
    return (
      <div className={cn("flex h-full items-center justify-center text-xs text-muted-foreground", className)}>
        <Loader2 className="mr-1.5 size-3.5 animate-spin" /> {tr("notes.loadingNotes")}</div>
    );
  }

  const isKeyPattern = kind === "keyPattern";
  const fieldWord = kind === "collection" ? tr("notes.fields") : tr("design.columns");
  /** 帮我补说明 (1.9.0): the AI's suggestions go to 「待确认的建议」, like agents' proposals. */
  const suggest = async () => {
    setAiState({ busy: true, text: null, error: false });
    const requestId = uid();
    aiRequest.current = requestId;
    try {
      const { aiApi } = await import("@/lib/ai");
      const r = await aiApi.run(
        requestId,
        { connId, database, task: "notes", input: { table: schema ? `${schema}.${name}` : name } },
        () => {},
      );
      const n = r.proposed ?? 0;
      setAiState({
        busy: false,
        error: false,
        text: r.refused
          ? tr("notes.aiDeclinedRequest")
          : n > 0
            ? tr("notes.aiMadeSuggestionsTheyreWritten", { n })
            : tr("notes.aiHasNoNewSuggestions"),
      });
    } catch (e) {
      const err = e as DbError;
      setAiState({ busy: false, error: err.code !== "AI_CANCELLED", text: err.code === "AI_CANCELLED" ? null : err.message });
    } finally {
      aiRequest.current = null;
    }
  };
  const noted = rows.filter((r) => columnNoted(colNote(r.name))).length;

  return (
    <div className={cn("flex h-full min-h-0 flex-col", className)}>
      <div className="flex min-h-9 shrink-0 flex-wrap items-center gap-x-2 gap-y-1 border-b border-border px-3 py-1 text-xs">
        <BookOpen className="size-3.5 shrink-0 text-muted-foreground" />
        <span className="shrink-0 whitespace-nowrap font-medium">{tr("palette.notes")}</span>
        {!isKeyPattern && rows.length > 0 && (
          <span className="min-w-0 truncate whitespace-nowrap text-muted-foreground">
            {tr("notes.noted", { noted, rowsCount: rows.length, fieldWord })}</span>
        )}
        <div className="ml-auto flex min-w-0 items-center justify-end gap-1 [&>button]:shrink-0">
          <FactsStatus facts={facts} job={job} error={factsError} />
          {job ? (
            <Button variant="ghost" size="sm" onClick={() => void notesApi.factsCancel(job.id)}>
              <X />
              {tr("tabs.cancel")}</Button>
          ) : (
            <Button
              variant="ghost"
              size="sm"
              onClick={() => void collect()}
              title={
                cfg?.environment === "prod"
                  ? tr("notes.productionConnectionReadOnlyStatemen")
                  : tr("notes.samplesUp5000Rows")
              }
            >
              <RefreshCw />
              {facts ? tr("notes.collectFactsAgain") : tr("notes.collectFactsTitle")}
            </Button>
          )}
          {!isKeyPattern &&
            (aiState.busy ? (
              <Button
                variant="ghost"
                size="sm"
                onClick={() => {
                  const id = aiRequest.current;
                  if (id) void import("@/lib/ai").then((m) => m.aiApi.cancel(id));
                }}
                title={tr("notes.cancelAIRequest")}
              >
                <Loader2 className="animate-spin" />
                {tr("tabs.cancel")}</Button>
            ) : (
              <Button
                variant="ghost"
                size="sm"
                onClick={() => void suggest()}
                title={tr("notes.letAISuggestTableColumn")}
              >
                <Sparkles />
                {tr("notes.aiNotes")}</Button>
            ))}
          <div className="mx-1 h-4 w-px bg-border" />
          <Button variant="ghost" size="sm" disabled={!dirty || saving} onClick={() => setDraft(baseRef.current)}>
            <Undo2 />
            {tr("tabs.discard")}</Button>
          <Button size="sm" disabled={!dirty || saving} onClick={() => void save()}>
            {saving ? <Loader2 className="animate-spin" /> : <Save />}
            {tr("notes.saveNotes")}</Button>
        </div>
      </div>
      {aiState.text && (
        <div
          className={cn(
            "flex shrink-0 items-center gap-1.5 border-b border-border px-3 py-1.5 text-xs",
            aiState.error ? "bg-destructive/10 text-destructive" : "bg-muted/50 text-muted-foreground",
          )}
        >
          <Sparkles className="size-3.5" />
          <span className="min-w-0 flex-1">{aiState.text}</span>
          <button className="rounded p-0.5 hover:bg-hover" onClick={() => setAiState({ busy: false, text: null, error: false })} title={tr("common.close")}>
            <X className="size-3" />
          </button>
        </div>
      )}
      {saveError && (
        <div className="flex shrink-0 items-center gap-1.5 border-b border-border bg-destructive/10 px-3 py-1.5 text-xs text-destructive">
          <AlertTriangle className="size-3.5" />
          {saveError}
        </div>
      )}

      <div className="min-h-0 flex-1 overflow-auto px-4 py-3">
        <section className="mb-4">
          <label className="mb-1 block text-xs font-medium text-muted-foreground">
            {kind === "collection" ? tr("notes.collectionNotes") : isKeyPattern ? tr("notes.notesTheseKeys") : tr("notes.tableNotes")}
            {facts?.comment && (
              <span className="ml-2 font-normal text-faint-foreground" title={tr("notes.commentDatabase")}>
                {tr("notes.comment", { comment: facts.comment })}
              </span>
            )}
          </label>
          <textarea
            value={draft.text ?? ""}
            onChange={(e) => setDraft((d) => ({ ...d, text: e.target.value }))}
            placeholder={isKeyPattern ? tr("notes.whatsStoredWhoWritesWhen") : tr("notes.oneFactPerLineWhats")}
            rows={3}
            spellCheck={false}
            className="w-full resize-y rounded-md border border-border bg-transparent px-2 py-1.5 text-[13px] leading-relaxed outline-none focus:border-primary"
            onKeyDown={(e) => {
              if (e.key === "s" && cmd(e)) {
                e.preventDefault();
                if (dirty) void save();
              }
            }}
          />
          {facts && <TableFactsLine facts={facts} />}
        </section>

        {hints.length > 0 && (
          <div className="mb-4 rounded-md border border-warning/40 bg-warning/10 px-3 py-2 text-xs">
            <div className="mb-1 flex items-center gap-1.5 font-medium text-warning">
              <Sparkles className="size-3.5" />
              {tr("notes.lookLikeStatusCodesEnums", { fieldWord })}</div>
            <div className="flex flex-wrap gap-1.5">
              {hints.map((h) => (
                <button
                  key={h.name}
                  type="button"
                  className="rounded border border-border bg-background px-1.5 py-0.5 font-mono text-[11.5px] hover:border-primary"
                  title={tr("notes.commonValues", { top: (h.top ?? []).map((t) => tr("notes.valueWithRatio", { value: t.value, ratio: ratioText(t.ratio) })).join(tr("common.commaSep")) })}
                  onClick={() => {
                    setCol(h.name, { values: valueDraft(colNote(h.name), h) });
                    setOpen((o) => ({ ...o, [h.name]: true }));
                    requestAnimationFrame(() =>
                      document.querySelector(`[data-note-col="${CSS.escape(h.name)}"] input[data-value-label]`)?.scrollIntoView({ block: "center" }),
                    );
                  }}
                >
                  {h.name} · {(() => {
                    const left = unlabeledValues(h, colNote(h.name)).length;
                    return left === (h.top?.length ?? 0) ? tr("notes.values", { left }) : tr("notes.valuesNotWrittenYet", { left });
                  })()}
                </button>
              ))}
            </div>
          </div>
        )}

        {!isKeyPattern && rows.length > 0 && (
          <section className="mb-4">
            <div className="mb-1 text-xs font-medium text-muted-foreground">{fieldWord}</div>
            <div className="overflow-hidden rounded-md border border-border">
              <div className="grid grid-cols-[minmax(120px,1.1fr)_minmax(160px,2fr)_90px_minmax(120px,1.4fr)_minmax(150px,1.4fr)] gap-x-2 border-b border-border bg-muted/50 px-2 py-1 text-[11px] text-muted-foreground">
                <span>{tr("notes.nameType")}</span>
                <span>{tr("notes.meaning")}</span>
                <span>{tr("notes.unitLabel")}</span>
                <span>{tr("notes.remark")}</span>
                <span>{tr("notes.seenData")}</span>
              </div>
              {rows.map((r) => {
                const n = colNote(r.name);
                const sens = isSensitive(r.name) || !!r.facts?.sensitive;
                const expanded = !!open[r.name];
                return (
                  <div key={r.name} data-note-col={r.name} className="border-b border-border last:border-b-0">
                    <div className="grid grid-cols-[minmax(120px,1.1fr)_minmax(160px,2fr)_90px_minmax(120px,1.4fr)_minmax(150px,1.4fr)] items-start gap-x-2 px-2 py-1.5">
                      <div className="min-w-0">
                        <div className="flex items-center gap-1">
                          <button
                            type="button"
                            title={expanded ? tr("notes.hideValueMeanings") : tr("notes.valueMeanings")}
                            className="flex size-4 shrink-0 items-center justify-center rounded text-muted-foreground hover:bg-hover"
                            onClick={() => setOpen((o) => ({ ...o, [r.name]: !expanded }))}
                          >
                            {expanded ? <ChevronDown className="size-3" /> : <ChevronRight className="size-3" />}
                          </button>
                          <span className="truncate font-mono text-[12px]" title={r.name}>
                            {r.name}
                          </span>
                          <button
                            type="button"
                            onClick={() => void toggleSensitive(r.name)}
                            title={
                              sens
                                ? tr("notes.sensitiveAIAgentCantRead")
                                : tr("notes.markSensitiveAIAgentCant")
                            }
                            className={cn(
                              "ml-auto flex size-5 shrink-0 items-center justify-center rounded hover:bg-hover",
                              sens ? "text-warning" : "text-faint-foreground",
                            )}
                          >
                            {sens ? <ShieldCheck className="size-3.5" /> : <Shield className="size-3.5" />}
                          </button>
                        </div>
                        <div className="truncate pl-5 font-mono text-[11px] text-muted-foreground">{r.type}</div>
                        {!!n.values?.length && !expanded && (
                          <div className="truncate pl-5 text-[11px] text-muted-foreground" title={n.values.map((v) => `${v.value}=${v.label}`).join(tr("common.commaSep"))}>
                            {n.values.map((v) => `${v.value}=${v.label}`).join(tr("common.commaSep"))}
                          </div>
                        )}
                      </div>
                      <CellInput value={n.meaning ?? ""} placeholder={r.facts?.comment ?? tr("notes.meaning")} onChange={(v) => setCol(r.name, { meaning: v })} />
                      <CellInput value={n.unit ?? ""} placeholder={tr("notes.unitLabel")} onChange={(v) => setCol(r.name, { unit: v })} />
                      <CellInput value={n.remark ?? ""} placeholder={tr("notes.remark")} onChange={(v) => setCol(r.name, { remark: v })} />
                      <ColumnFactsCell facts={r.facts} sensitive={sens} />
                    </div>
                    {expanded && (
                      <ValuesEditor
                        values={n.values ?? []}
                        facts={sens ? undefined : r.facts}
                        onChange={(values) => setCol(r.name, { values })}
                      />
                    )}
                  </div>
                );
              })}
            </div>
          </section>
        )}

        {view.relations.length > 0 && (
          <section className="mb-4">
            <div className="mb-1 flex items-center gap-1 text-xs font-medium text-muted-foreground">
              <Link2 className="size-3.5" />
              {tr("notes.virtualRelationsAddedERDiagram")}</div>
            <ul className="flex flex-col gap-1 text-xs">
              {view.relations.map((r) => (
                <li key={r.id} className="rounded border border-border px-2 py-1">
                  <span className="font-mono">
                    {r.from.name}({r.fromColumns.join(", ")}) → {r.to.schema ? `${r.to.schema}.` : ""}
                    {r.to.name}({r.toColumns.join(", ")})
                  </span>
                  {r.note && <span className="ml-2 text-muted-foreground">{r.note}</span>}
                </li>
              ))}
            </ul>
          </section>
        )}

        {view.terms.length > 0 && (
          <section className="mb-4">
            <div className="mb-1 text-xs font-medium text-muted-foreground">{tr("notes.relatedTerms")}</div>
            <ul className="flex flex-col gap-1 text-xs">
              {view.terms.map((t) => (
                <li key={t.id} className="rounded border border-border px-2 py-1">
                  <span className="font-medium">{t.name}</span>
                  <span className="ml-2 text-muted-foreground">{t.definition}</span>
                </li>
              ))}
            </ul>
          </section>
        )}
      </div>
    </div>
  );
}

function CellInput({ value, placeholder, onChange }: { value: string; placeholder: string; onChange: (v: string) => void }) {
  return (
    <input
      value={value}
      placeholder={placeholder}
      spellCheck={false}
      onChange={(e) => onChange(e.target.value)}
      className="h-6 min-w-0 rounded border border-transparent bg-transparent px-1 text-[12.5px] outline-none placeholder:text-faint-foreground hover:border-border focus:border-primary"
    />
  );
}

function ValuesEditor({ values, facts, onChange }: { values: ValueNote[]; facts?: ColumnFacts; onChange: (v: ValueNote[]) => void }) {
  const ratio = (v: string) => facts?.top?.find((t) => t.value === v)?.ratio;
  const missing = (facts?.top ?? []).filter((t) => !values.some((v) => v.value === t.value));
  const set = (i: number, patch: Partial<ValueNote>) => onChange(values.map((v, k) => (k === i ? { ...v, ...patch } : v)));
  return (
    <div className="mb-2 ml-7 mr-2 rounded-md border border-border bg-muted/30 px-2 py-1.5">
      <div className="mb-1 text-[11px] text-muted-foreground">{tr("notes.valueMeaningsE")}</div>
      {values.map((v, i) => (
        <div key={i} className="flex items-center gap-1.5 py-0.5">
          <input
            value={v.value}
            placeholder={tr("design.value")}
            spellCheck={false}
            onChange={(e) => set(i, { value: e.target.value })}
            className="h-6 w-28 rounded border border-border bg-background px-1 font-mono text-[12px] outline-none focus:border-primary"
          />
          <span className="text-muted-foreground">=</span>
          <input
            data-value-label=""
            value={v.label}
            placeholder={tr("notes.meaning")}
            spellCheck={false}
            onChange={(e) => set(i, { label: e.target.value })}
            className="h-6 min-w-0 flex-1 rounded border border-border bg-background px-1 text-[12.5px] outline-none focus:border-primary"
          />
          <span className="w-14 text-right text-[11px] text-muted-foreground tabular-nums">{ratioText(ratio(v.value))}</span>
          <button
            type="button"
            title={tr("users.deleteVerb")}
            onClick={() => onChange(values.filter((_, k) => k !== i))}
            className="flex size-5 items-center justify-center rounded text-muted-foreground hover:bg-hover hover:text-foreground"
          >
            <Trash2 className="size-3" />
          </button>
        </div>
      ))}
      <div className="mt-1 flex flex-wrap items-center gap-1.5">
        <Button variant="ghost" size="sm" onClick={() => onChange([...values, { value: "", label: "" }])}>
          <Plus />
          {tr("notes.addValue")}</Button>
        {missing.length > 0 && (
          <Button variant="ghost" size="sm" onClick={() => onChange([...values, ...missing.map((t) => ({ value: t.value, label: "" }))])}>
            <Sparkles />
            {tr("notes.listCommonValuesData", { missingCount: missing.length })}</Button>
        )}
      </div>
    </div>
  );
}

function ColumnFactsCell({ facts, sensitive }: { facts?: ColumnFacts; sensitive: boolean }) {
  if (sensitive) return <span className="text-[11px] text-warning">{tr("notes.sensitiveTypeOnlyValuesNot")}</span>;
  if (!facts) return <span className="text-[11px] text-faint-foreground">—</span>;
  const parts: string[] = [];
  if (facts.nullRatio !== undefined) parts.push(tr("notes.null", { nullRatio: ratioText(facts.nullRatio) }));
  if (facts.distinct !== undefined) parts.push(tr("notes.distinctValues", { atLeast: facts.distinctMore ? "≥" : "", distinct: formatCount(facts.distinct) }));
  if (facts.min !== undefined && facts.max !== undefined) parts.push(`${facts.min} ~ ${facts.max}`);
  const top = (facts.top ?? []).slice(0, 4).map((t) => `${t.value || "''"} ${ratioText(t.ratio)}`);
  return (
    <div className="min-w-0 text-[11px] text-muted-foreground" title={(facts.top ?? []).map((t) => tr("notes.valueColonRatio", { value: t.value, ratio: ratioText(t.ratio) })).join("\n")}>
      <div className="truncate">{parts.join(" · ") || "—"}</div>
      {top.length > 0 && <div className="truncate font-mono">{top.join(tr("common.commaSep"))}</div>}
    </div>
  );
}

function TableFactsLine({ facts }: { facts: NonNullable<TableView["facts"]> }) {
  const parts: string[] = [];
  if (facts.rowsEstimate !== undefined) parts.push(tr("notes.about", { rowsEstimate: formatCount(facts.rowsEstimate), unit: facts.kind === "keyPattern" ? tr("notes.keys") : tr("explain.rowsUnit") }));
  if (facts.keyType) parts.push(tr("notes.type", { keyType: facts.keyType }));
  if (facts.sampled) parts.push(tr("notes.sampled", { sampled: formatCount(facts.sampled), unit: facts.kind === "keyPattern" ? tr("notes.keysInline") : tr("notes.rows"), method: facts.method ? tr("notes.methodInParens", { method: facts.method }) : "" }));
  return (
    <div className="mt-1 flex items-center gap-1.5 text-[11px] text-muted-foreground">
      {parts.join(" · ")}
      {facts.error && (
        <span className="flex items-center gap-1 text-destructive">
          <AlertTriangle className="size-3" />
          {facts.error}
        </span>
      )}
    </div>
  );
}

function FactsStatus({ facts, job, error }: { facts: TableView["facts"]; job: { done: number; total: number } | null; error: string | null }) {
  if (job)
    return (
      <span className="flex items-center gap-1 text-muted-foreground">
        <Loader2 className="size-3 animate-spin" />
        {tr("notes.collecting", { done: job.done, total: job.total })}
      </span>
    );
  if (error)
    return (
      <span className="max-w-60 truncate text-destructive" title={error}>
        {error}
      </span>
    );
  return <span className="min-w-0 truncate whitespace-nowrap text-muted-foreground">{facts ? tr("notes.factsCollected", { collectedAt: agoText(facts.collectedAt) }) : tr("notes.noFactsCollectedYet")}</span>;
}
