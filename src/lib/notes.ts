// Notes about a database (1.8.0): types, commands (src-tauri/src/commands/notes.rs) and the
// small pure helpers the views and the main bundle share. The pages themselves load on demand.
import { invoke } from "@/lib/invoke";

import { toDbError } from "@/lib/api";
import type { VirtualRelation } from "@/lib/er";
import type { DbError } from "@/lib/types";
import { tr } from "@/i18n";

export type TargetKind = "table" | "collection" | "keyPattern";

export interface ValueNote {
  value: string;
  label: string;
}

export interface ColumnNote {
  name: string;
  meaning?: string;
  unit?: string;
  values?: ValueNote[];
  remark?: string;
  updatedAt?: number;
}

export interface TableNote {
  schema?: string | null;
  name: string;
  kind?: TargetKind;
  text?: string;
  columns?: ColumnNote[];
  updatedAt?: number;
}

export interface Term {
  id: string;
  name: string;
  definition: string;
  sql?: string;
  tables?: string[];
  updatedAt?: number;
}

export interface Example {
  id: string;
  favoriteId?: string | null;
  title: string;
  sql: string;
  note?: string;
  updatedAt?: number;
}

export interface TopValue {
  value: string;
  ratio: number;
}

export interface ColumnFacts {
  name: string;
  dataType: string;
  comment?: string;
  sensitive: boolean;
  key?: boolean;
  sampled: number;
  nullRatio?: number;
  distinct?: number;
  distinctMore?: boolean;
  top?: TopValue[];
  min?: string;
  max?: string;
  enumLike?: boolean;
}

export interface TableFacts {
  schema?: string | null;
  name: string;
  kind: TargetKind;
  comment?: string;
  rowsEstimate?: number;
  keyType?: string;
  sampled: number;
  method?: string;
  columns: ColumnFacts[];
  collectedAt: number;
  error?: string;
}

export interface TableView {
  note: TableNote;
  facts: TableFacts | null;
  /** Columns / field paths marked sensitive (the 1.7.0 marks). */
  sensitive: string[];
  relations: VirtualRelation[];
  terms: Term[];
}

export interface BriefColumn {
  name: string;
  summary: string;
  values?: [string, string][];
}

export interface BriefTable {
  schema?: string | null;
  name: string;
  text?: string;
  columns?: BriefColumn[];
}

export interface BriefTerm {
  id: string;
  name: string;
  definition: string;
}

export interface Brief {
  tables: BriefTable[];
  terms: BriefTerm[];
}

export interface Fields {
  text?: string;
  meaning?: string;
  unit?: string;
  values?: ValueNote[];
  remark?: string;
  sql?: string;
  tables?: string[];
}

export interface Target {
  kind: TargetKind;
  schema?: string | null;
  table: string;
  column?: string | null;
  term?: string | null;
}

export interface ProposalView {
  id: string;
  connId: string;
  connName: string;
  database: string;
  client: string;
  createdAt: number;
  target: Target;
  fields: Fields;
  reason?: string;
  label: string;
  current: Fields;
}

export interface OverviewTable {
  schema?: string | null;
  name: string;
  kind: TargetKind;
  hasText: boolean;
  notedColumns: number;
  columns: number;
  enumHints: number;
  text?: string;
}

export interface Overview {
  tables: OverviewTable[];
  terms: Term[];
  examples: Example[];
  proposals: ProposalView[];
  factsAt: number;
  factsTables: number;
  elapsedMs: number;
}

export interface FactsPlan {
  statements: string[];
  tables: number;
  production: boolean;
  skippedSensitive: number;
  /** Names this plan when starting it (production: the run must match it). */
  token: string;
}

export type ItemKey =
  | { type: "table"; schema: string | null; table: string }
  | { type: "column"; schema: string | null; table: string; column: string }
  | { type: "term"; name: string }
  | { type: "example"; title: string };

export interface Conflict {
  index: number;
  key: ItemKey;
  label: string;
  mine: string;
  theirs: string;
}

export interface MdImportPreview {
  token: string;
  added: number;
  same: number;
  conflicts: Conflict[];
}

export interface CommentsPreview {
  token: string;
  /** `mayRebuild`: MySQL without ALGORITHM=INSTANT — the table may be copied / rebuilt. */
  tables: { schema: string | null; table: string; statements: string[]; mayRebuild: boolean }[];
  warnings: string[];
  unchanged: number;
  /** Sensitive columns whose value meanings are left out (`table.column`). */
  sensitiveWithoutValues: string[];
  production: boolean;
  confirmName: string;
}

export interface CommentsResult {
  done: string[];
  failed: string | null;
  error: DbError | null;
  /** The failed table's statements that already took effect (it was changed only in part). */
  partial: string[];
  notRun: string[];
  /** MySQL refused the online algorithm for these tables: written only if the owner agrees to a rebuild. */
  needsRebuild: [string | null, string][];
  /** Columns whose definition is not the same afterwards (apart from the comment). */
  definitionChanged: string[];
}

/** A sensitive mark covering a column; `exact`: for exactly this database / schema. */
export interface MarkView {
  label: string;
  exact: boolean;
}

export interface MdExport {
  items: number;
  sensitiveLeftOut: number;
}

export interface ExampleUse {
  connId: string;
  database: string;
  example: Example;
}

/** `[schema, table]` pairs; `null` = every table. */
export type Only = [string | null, string][] | null;

/** `notes-facts` events. */
export type FactsEvent =
  | { job: string; done: number; total: number; current: string; finished?: undefined }
  | { job: string; finished: true; tables?: number; error?: DbError; cancelled: boolean; connId: string; database: string };

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    throw toDbError(e);
  }
}

export const notesApi = {
  table: (connId: string, database: string, schema: string | null, table: string, kind?: TargetKind) =>
    call<TableView>("notes_table", { connId, database, schema, table, kind: kind ?? null }),
  brief: (connId: string, database: string) => call<Brief>("notes_brief", { connId, database }),
  overview: (connId: string, database: string) => call<Overview>("notes_overview", { connId, database }),
  has: (connId: string) => call<boolean>("notes_has", { connId }),
  saveTable: (connId: string, database: string, note: TableNote) => call<TableNote>("notes_save_table", { connId, database, note }),
  saveColumn: (connId: string, database: string, schema: string | null, table: string, kind: TargetKind, column: ColumnNote) =>
    call<void>("notes_save_column", { connId, database, schema, table, kind, column }),
  saveTerm: (connId: string, database: string, term: Term) => call<Term>("notes_save_term", { connId, database, term }),
  deleteTerm: (connId: string, database: string, id: string) => call<void>("notes_delete_term", { connId, database, id }),
  saveExample: (connId: string, database: string, example: Example) =>
    call<Example>("notes_save_example", { connId, database, example }),
  deleteExample: (connId: string, database: string, id: string) => call<void>("notes_delete_example", { connId, database, id }),
  favoriteExamples: () => call<ExampleUse[]>("notes_favorite_examples"),
  /** `includeBroader`: also remove the wider marks that cover the column (the owner saw them listed). */
  setSensitive: (
    connId: string,
    database: string,
    schema: string | null,
    table: string,
    column: string,
    sensitive: boolean,
    includeBroader = false,
  ) => call<void>("notes_set_sensitive", { connId, database, schema, table, column, sensitive, includeBroader }),
  sensitiveMarks: (connId: string, database: string, schema: string | null, table: string, column: string) =>
    call<MarkView[]>("notes_sensitive_marks", { connId, database, schema, table, column }),
  factsPlan: (connId: string, database: string, only: Only) => call<FactsPlan>("notes_facts_plan", { connId, database, only }),
  /** `token`: the plan the owner confirmed (production). */
  factsStart: (connId: string, database: string, only: Only, confirmed: boolean, token: string | null = null) =>
    call<string>("notes_facts_start", { connId, database, only, confirmed, token }),
  factsCancel: (job: string) => call<void>("notes_facts_cancel", { job }),
  exportMd: (connId: string, database: string, path: string, includeSensitiveValues = false) =>
    call<MdExport>("notes_export_md", { connId, database, path, includeSensitiveValues }),
  mdFileName: (database: string) => call<string>("notes_md_file_name", { database }),
  importMdPreview: (connId: string, database: string, path: string) =>
    call<MdImportPreview>("notes_import_md_preview", { connId, database, path }),
  /** `take`: indexes of the conflicts where the file wins. */
  importMdApply: (token: string, take: number[]) => call<number>("notes_import_md_apply", { token, take }),
  importComments: (connId: string, database: string) => call<number>("notes_import_comments", { connId, database }),
  /** `allowRebuild`: the owner agreed that MySQL may rebuild the tables (no ALGORITHM=INSTANT). */
  commentsPlan: (connId: string, database: string, only: Only, allowRebuild = false) =>
    call<CommentsPreview>("notes_comments_plan", { connId, database, only, allowRebuild }),
  commentsApply: (token: string, typedName: string | null) => call<CommentsResult>("notes_comments_apply", { token, typedName }),
  commentsCancel: (token: string) => call<void>("notes_comments_cancel", { token }),
  proposals: (connId?: string | null, database?: string | null) =>
    call<ProposalView[]>("notes_proposals", { connId: connId ?? null, database: database ?? null }),
  /** `edited` only with a single id (edit, then accept). */
  accept: (ids: string[], edited?: Fields | null) => call<void>("notes_proposal_accept", { ids, edited: edited ?? null }),
  reject: (ids: string[]) => call<void>("notes_proposal_reject", { ids }),
  proposalCount: () => call<number>("notes_proposal_count"),
};

// ---- Pure helpers --------------------------------------------------------------------------

/** `schema.name` or `name`: the key the brief and the overview use. */
export function tableKey(schema: string | null | undefined, name: string): string {
  return schema ? `${schema}.${name}` : name;
}

/** The first `lines` non-empty lines of a note, cut to `max` characters. */
export function firstLines(text: string | undefined | null, lines = 2, max = 160): string {
  if (!text) return "";
  const out = text
    .split("\n")
    .map((l) => l.trim())
    .filter(Boolean)
    .slice(0, lines)
    .join("\n");
  return out.length > max ? `${out.slice(0, max - 1)}…` : out;
}

/** One line for a column: meaning, unit, values (as in the completion popup and the tooltips). */
export function columnSummary(c: ColumnNote): string {
  const parts: string[] = [];
  let head = c.meaning?.trim() ?? "";
  if (c.unit?.trim()) head = head ? tr("notes.headWithUnit", { head, unit: c.unit.trim() }) : tr("notes.unit", { unit: c.unit.trim() });
  if (head) parts.push(head);
  if (c.values?.length) parts.push(c.values.map((v) => `${v.value}=${v.label}`).join(tr("common.commaSep")));
  if (c.remark?.trim()) parts.push(c.remark.trim().split("\n")[0]);
  return parts.join(tr("common.semiSep"));
}

export function columnNoted(c: ColumnNote | undefined): boolean {
  return !!c && !!(c.meaning?.trim() || c.unit?.trim() || c.values?.length || c.remark?.trim());
}

/** The common values of a column that have no meaning written yet. */
export function unlabeledValues(facts: ColumnFacts, note: ColumnNote | undefined): string[] {
  const have = new Set((note?.values ?? []).map((v) => v.value));
  return (facts.top ?? []).map((t) => t.value).filter((v) => !have.has(v));
}

/**
 * Columns whose sampled values look like codes (few distinct values, repeated) and some of
 * whose common values have no meaning written yet: the 「补全值的含义」 prompt lists them.
 */
export function enumHints(facts: TableFacts | null, note: TableNote | null, sensitive: string[] = []): ColumnFacts[] {
  if (!facts) return [];
  const hidden = new Set(sensitive.map((s) => s.toLowerCase()));
  return facts.columns.filter((c) => {
    if (!c.enumLike || c.sensitive || hidden.has(c.name.toLowerCase()) || !c.top?.length) return false;
    const n = note?.columns?.find((x) => x.name === c.name);
    return unlabeledValues(c, n).length > 0;
  });
}

/** Value rows to edit for an enum-like column: the noted ones first, then common values not yet noted. */
export function valueDraft(note: ColumnNote | undefined, facts: ColumnFacts | undefined): ValueNote[] {
  const out = (note?.values ?? []).map((v) => ({ ...v }));
  const have = new Set(out.map((v) => v.value));
  for (const t of facts?.top ?? []) if (!have.has(t.value)) out.push({ value: t.value, label: "" });
  return out;
}

/** Brief lookup: table (case-insensitive fallback), column summaries and value labels. */
export class BriefIndex {
  private tables = new Map<string, BriefTable>();
  private lower = new Map<string, BriefTable>();
  private byName = new Map<string, BriefTable>();

  constructor(readonly brief: Brief) {
    for (const t of brief.tables) {
      const k = tableKey(t.schema, t.name);
      this.tables.set(k, t);
      this.lower.set(k.toLowerCase(), t);
      if (!this.byName.has(t.name.toLowerCase())) this.byName.set(t.name.toLowerCase(), t);
    }
  }

  /** `schema` may be unknown (`undefined`): then any schema with that table name. */
  table(schema: string | null | undefined, name: string): BriefTable | undefined {
    if (schema === undefined) return this.byName.get(name.toLowerCase());
    const k = tableKey(schema, name);
    return this.tables.get(k) ?? this.lower.get(k.toLowerCase());
  }

  column(schema: string | null | undefined, table: string, column: string): BriefColumn | undefined {
    const t = this.table(schema, table);
    return t?.columns?.find((c) => c.name === column) ?? t?.columns?.find((c) => c.name.toLowerCase() === column.toLowerCase());
  }

  /** The noted meaning of a cell value (`1` → `待支付`). */
  valueLabel(schema: string | null | undefined, table: string, column: string, value: string): string | undefined {
    return this.column(schema, table, column)?.values?.find(([v]) => v === value)?.[1];
  }
}

const fieldLabels = (): [keyof Fields, string][] => [
  ["text", tr("users.description")],
  ["meaning", tr("notes.meaning")],
  ["unit", tr("notes.unitLabel")],
  ["values", tr("notes.valueMeanings")],
  ["remark", tr("notes.remark")],
  ["sql", "SQL"],
  ["tables", tr("notes.relatedTables")],
];

export function fieldText(f: Fields, key: keyof Fields): string {
  const v = f[key];
  if (v === undefined || v === null) return "";
  if (key === "values") return (v as ValueNote[]).map((x) => `${x.value}=${x.label}`).join("\n");
  if (key === "tables") return (v as string[]).join(tr("common.listSep"));
  return String(v);
}

/** The fields a proposal changes, with the current text beside the proposed one. */
/** Line by line: which old lines the proposal drops and which new ones it adds (the rest are
 * kept), so a proposal adding one value does not show every value as struck out. */
export function lineDiff(old: string, next: string): { old: { text: string; changed: boolean }[]; new: { text: string; changed: boolean }[] } {
  const a = old ? old.split("\n") : [];
  const b = next ? next.split("\n") : [];
  const inA = new Set(a);
  const inB = new Set(b);
  return { old: a.map((text) => ({ text, changed: !inB.has(text) })), new: b.map((text) => ({ text, changed: !inA.has(text) })) };
}

export function proposalDiff(p: { fields: Fields; current: Fields }): { key: keyof Fields; label: string; old: string; new: string }[] {
  const out: { key: keyof Fields; label: string; old: string; new: string }[] = [];
  for (const [key, label] of fieldLabels()) {
    if (p.fields[key] === undefined || p.fields[key] === null) continue;
    const next = fieldText(p.fields, key);
    const old = fieldText(p.current, key);
    out.push({ key, label, old, new: next });
  }
  return out;
}

/** Coverage counts for the overview's header. */
export function coverage(tables: OverviewTable[]): { tables: number; described: number; columns: number; noted: number; hints: number } {
  let described = 0;
  let columns = 0;
  let noted = 0;
  let hints = 0;
  for (const t of tables) {
    if (t.hasText) described++;
    columns += t.columns;
    noted += Math.min(t.notedColumns, t.columns || t.notedColumns);
    hints += t.enumHints;
  }
  return { tables: tables.length, described, columns, noted, hints };
}

export function percent(n: number, of: number): string {
  if (!of) return "—";
  return `${Math.round((n / of) * 100)}%`;
}

/** `ratio` (0–1) as a short percentage. */
export function ratioText(r: number | undefined): string {
  if (r === undefined) return "";
  if (r === 0) return "0%";
  if (r < 0.001) return "<0.1%";
  return `${(r * 100).toFixed(r < 0.1 ? 1 : 0)}%`;
}

export function agoText(at: number, now = Date.now()): string {
  if (!at) return tr("notes.neverCollected");
  const s = Math.max(0, Math.round((now - at) / 1000));
  if (s < 60) return tr("notes.justNow");
  if (s < 3600) return tr("notes.minAgo", { Math: Math.floor(s / 60) });
  if (s < 86400) return tr("notes.hAgo", { Math: Math.floor(s / 3600) });
  return tr("notes.dAgo", { Math: Math.floor(s / 86400) });
}

/** Notes text search for ⌘K: tables (text, columns) and terms whose words contain the query. */
/** One line of `text` for a search row, starting a little before `q` when the match is further
 * in than a row shows (so the matched words are visible, not cut off by the ellipsis). */
export function matchSnippet(text: string, q: string, max = 120): string {
  const flat = text.replace(/\s*\n\s*/g, " ").trim();
  const at = q ? flat.toLowerCase().indexOf(q.toLowerCase()) : -1;
  const from = at > 20 ? at - 12 : 0;
  const out = flat.slice(from, from + max);
  return (from ? "…" : "") + out + (from + max < flat.length ? "…" : "");
}

export function searchBrief(brief: Brief, query: string, limit = 20): { kind: "table" | "column" | "term"; table?: BriefTable; column?: BriefColumn; term?: BriefTerm; text: string }[] {
  const q = query.trim().toLowerCase();
  if (!q) return [];
  const out: { kind: "table" | "column" | "term"; table?: BriefTable; column?: BriefColumn; term?: BriefTerm; text: string }[] = [];
  for (const term of brief.terms) {
    if (out.length >= limit) return out;
    if (term.name.toLowerCase().includes(q) || term.definition.toLowerCase().includes(q)) out.push({ kind: "term", term, text: matchSnippet(term.definition, q) });
  }
  for (const t of brief.tables) {
    if (out.length >= limit) break;
    if (t.text && t.text.toLowerCase().includes(q)) out.push({ kind: "table", table: t, text: matchSnippet(t.text, q) });
    for (const c of t.columns ?? []) {
      if (out.length >= limit) break;
      if (c.summary.toLowerCase().includes(q)) out.push({ kind: "column", table: t, column: c, text: matchSnippet(c.summary, q) });
    }
  }
  return out;
}
