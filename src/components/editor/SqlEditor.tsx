import {
  autocompletion,
  closeBrackets,
  closeBracketsKeymap,
  closeCompletion,
  type Completion,
  CompletionContext,
  type CompletionResult,
  completionKeymap,
  startCompletion,
} from "@codemirror/autocomplete";
import { addCursorAbove, addCursorBelow, defaultKeymap, history, historyKeymap, indentWithTab } from "@codemirror/commands";
import { MySQL, PostgreSQL, SQLite, StandardSQL, sql, type SQLConfig } from "@codemirror/lang-sql";
import { bracketMatching, HighlightStyle, indentOnInput, syntaxHighlighting } from "@codemirror/language";
import { highlightSelectionMatches, searchKeymap, selectNextOccurrence, selectSelectionMatches } from "@codemirror/search";
import {
  Compartment,
  EditorSelection,
  EditorState,
  Facet,
  Prec,
  RangeSetBuilder,
  StateEffect,
  StateField,
} from "@codemirror/state";
import {
  crosshairCursor,
  Decoration,
  type DecorationSet,
  drawSelection,
  EditorView,
  highlightActiveLine,
  highlightActiveLineGutter,
  keymap,
  lineNumbers,
  placeholder,
  rectangularSelection,
} from "@codemirror/view";
import { tags as t } from "@lezer/highlight";
import { forwardRef, useEffect, useImperativeHandle, useMemo, useRef } from "react";

import { type EditorCommand, registerEditor } from "@/lib/commands";
import { delimiterAt, dialectOf, quoteIdent, splitStatements, statementIn, type Dialect, type Statement } from "@/lib/sql";
import { joinContext, joinTableOptions, onOptions } from "@/lib/sqlJoin";
import { scopeCompletion } from "@/lib/sqlScope";
import type { CompletionTable, DbKind, TableLink } from "@/lib/types";
import type { BriefIndex } from "@/lib/notes";
import { WINDOWS } from "@/lib/platform";
import { tr } from "@/i18n";

/** Colors come from CSS variables, so the editor follows the system appearance. */
export const highlight = HighlightStyle.define([
  { tag: [t.keyword, t.operatorKeyword, t.modifier], color: "var(--syn-keyword)" },
  { tag: [t.string, t.special(t.string)], color: "var(--syn-string)" },
  { tag: [t.number, t.bool, t.null], color: "var(--syn-number)" },
  { tag: [t.lineComment, t.blockComment, t.comment], color: "var(--syn-comment)", fontStyle: "italic" },
  { tag: [t.operator, t.punctuation, t.paren, t.squareBracket, t.brace], color: "var(--syn-operator)" },
  { tag: [t.typeName, t.standard(t.name)], color: "var(--syn-type)" },
  { tag: t.special(t.name), color: "var(--syn-name)" },
  // JavaScript (MongoDB shell)
  { tag: [t.function(t.propertyName), t.function(t.variableName)], color: "var(--syn-type)" },
  { tag: t.regexp, color: "var(--syn-string)" },
]);

export const flashEffect = StateEffect.define<{ from: number; to: number } | null>();
export const errorEffect = StateEffect.define<{ from: number; to: number } | null>();

export const marksField = StateField.define({
  create: () => Decoration.none,
  update(deco, tr) {
    deco = deco.map(tr.changes);
    for (const e of tr.effects) {
      if (e.is(flashEffect) || e.is(errorEffect)) {
        const cls = e.is(flashEffect) ? "cm-statement-flash" : "cm-error-mark";
        deco = deco.update({ filter: (_f, _t, v) => v.spec.class !== cls });
        if (e.value && e.value.to > e.value.from) {
          deco = deco.update({ add: [Decoration.mark({ class: cls }).range(e.value.from, e.value.to)] });
        }
      }
    }
    if (tr.docChanged) deco = deco.update({ filter: (_f, _t, v) => v.spec.class !== "cm-error-mark" });
    return deco;
  },
  provide: (f) => EditorView.decorations.from(f),
});

// ---- Statements of the document and the one ⌘↵ runs --------------------------------------

const dialectFacet = Facet.define<Dialect, Dialect>({ combine: (v) => v[0] ?? "generic" });

/** Beyond this size the document is only split on demand (no live highlight). */
const LIVE_SPLIT_LIMIT = 300_000;

function split(state: EditorState): Statement[] | null {
  if (state.doc.length > LIVE_SPLIT_LIMIT) return null;
  return splitStatements(state.doc.toString(), { dialect: state.facet(dialectFacet) });
}

const statementsField = StateField.define<Statement[] | null>({
  create: split,
  update(value, tr) {
    const dialectChanged = tr.startState.facet(dialectFacet) !== tr.state.facet(dialectFacet);
    return tr.docChanged || dialectChanged ? split(tr.state) : value;
  },
});

/** Statements of the whole document (split now when the document is too big to track live). */
function allStatements(state: EditorState): Statement[] {
  return state.field(statementsField) ?? splitStatements(state.doc.toString(), { dialect: state.facet(dialectFacet) });
}

function currentStatement(state: EditorState): Statement | null {
  return statementIn(allStatements(state), state.selection.main.head, (a, b) => state.sliceDoc(a, b));
}

/** Lines of the statement under the cursor, when the document holds more than one. */
function currentDecorations(state: EditorState): DecorationSet {
  const list = state.field(statementsField);
  const sel = state.selection.main;
  if (!list || list.length < 2 || !sel.empty) return Decoration.none;
  const st = statementIn(list, sel.head, (a, b) => state.sliceDoc(a, b));
  if (!st) return Decoration.none;
  const b = new RangeSetBuilder<Decoration>();
  const first = state.doc.lineAt(st.from).number;
  const last = state.doc.lineAt(st.to).number;
  for (let n = first; n <= last; n++) {
    b.add(state.doc.line(n).from, state.doc.line(n).from, Decoration.line({ class: "cm-current-statement" }));
  }
  return b.finish();
}

const currentField = StateField.define<DecorationSet>({
  create: currentDecorations,
  update(deco, tr) {
    const dialectChanged = tr.startState.facet(dialectFacet) !== tr.state.facet(dialectFacet);
    return tr.docChanged || tr.selection || dialectChanged ? currentDecorations(tr.state) : deco;
  },
  provide: (f) => EditorView.decorations.from(f),
});

function languageOf(kind: DbKind) {
  switch (kind) {
    case "postgres":
      return PostgreSQL;
    case "mysql":
      return MySQL;
    case "sqlite":
      return SQLite;
    default:
      return StandardSQL;
  }
}

function completionConfig(kind: DbKind, tables: CompletionTable[], notes?: BriefIndex | null): SQLConfig {
  const schema: Record<string, (string | Completion)[]> = {};
  for (const tbl of tables) {
    const key = tbl.schema && tbl.schema !== "public" ? `${tbl.schema}.${tbl.name}` : tbl.name;
    // Columns with notes (1.8.0) carry them: a short detail beside the name, the whole line
    // in the info panel. Plain names otherwise, so completion costs the same as before.
    const noted = notes?.table(tbl.schema ?? null, tbl.name)?.columns;
    schema[key] = noted?.length ? tbl.columns.map((c) => columnCompletion(c, noted.find((n) => n.name === c)?.summary)) : tbl.columns;
  }
  return { dialect: languageOf(kind), schema, upperCaseKeywords: true };
}

function columnCompletion(name: string, summary: string | undefined): string | Completion {
  if (!summary) return name;
  return { label: name, type: "property", detail: shortNote(summary), info: summary };
}

function shortNote(summary: string): string {
  return summary.length > 24 ? `${summary.slice(0, 23)}…` : summary;
}

// ---- JOIN completion (foreign keys and the ER diagram's virtual relations) ------------------

interface JoinData {
  links: TableLink[];
  kind: DbKind;
}

/** Tables to join after `JOIN`, conditions after `JOIN t ON`; listed above the other completions. */
function joinCompletions(data: () => JoinData) {
  return (ctx: CompletionContext): CompletionResult | null => {
    const { links, kind } = data();
    if (links.length === 0) return null;
    const st = currentStatement(ctx.state);
    const start = Math.max(st && st.from <= ctx.pos ? st.from : 0, ctx.pos - 20_000);
    const before = ctx.state.sliceDoc(start, ctx.pos);
    const jc = joinContext(before);
    if (!jc) return null;
    const style = kind === "mysql" ? "mysql" : "ansi";
    // PostgreSQL: unqualified names are the `public` schema's (the default search_path).
    const defaultSchema = kind === "postgres" ? "public" : null;
    const options =
      jc.kind === "table" ? joinTableOptions(jc, links, style, defaultSchema) : onOptions(jc, links, style, defaultSchema);
    if (options.length === 0) return null;
    return {
      from: start + jc.from,
      options: options.map((o, i) => ({
        label: o.label,
        apply: o.apply,
        detail: o.detail,
        type: "join",
        boost: 99 - Math.min(i, 50),
      })),
    };
  };
}

// ---- Multiple cursors (also used by the Mongo editor) --------------------------------------

/**
 * Several cursors: ⌥-drag selects a rectangle (crosshair while ⌥ is held), ⌥⌘↑ / ⌥⌘↓ add a
 * cursor on the line above / below, ⌃G (and ⌘D) selects the next occurrence, ⇧⌘L all of
 * them. The keys also come through the 编辑 menu (`registerEditorCommands`).
 */
export function multiCursor() {
  return [
    EditorState.allowMultipleSelections.of(true),
    rectangularSelection(),
    crosshairCursor(),
    // Windows: Ctrl+G is "find next" there (the search keymap); the app's key comes through App.
    WINDOWS ? [] : keymap.of([{ key: "Ctrl-g", run: selectNextOccurrence, preventDefault: true }]),
  ];
}

const EDITOR_COMMAND_RUN: Record<EditorCommand, (v: EditorView) => boolean> = {
  add_cursor_above: addCursorAbove,
  add_cursor_below: addCursorBelow,
  select_next_occurrence: selectNextOccurrence,
  select_all_occurrences: selectSelectionMatches,
};

/** Windows: Ctrl+Space turns a Chinese input method on and off, so completion has a second key. */
export const windowsCompletionKeys = WINDOWS ? [{ key: "Alt-/", run: startCompletion }] : [];

/** The 编辑 menu's cursor commands act on this editor while it has the focus. */
export function registerEditorCommands(v: EditorView): () => void {
  return registerEditor(v.dom, (id) => {
    EDITOR_COMMAND_RUN[id](v);
  });
}

// ---- Columns of CTEs and subqueries (`WITH t AS (…) SELECT t.|`, `FROM (…) s` → `s.|`) --------

interface ScopeData {
  kind: DbKind;
  /** Columns by lower-case `name` and `schema.name`. */
  tables: Map<string, string[]>;
  /** The short note shown beside a noted column, by the same keys as `tables`. */
  details: Map<string, Map<string, string>>;
}

function tableIndex(tables: CompletionTable[], notes?: BriefIndex | null): { tables: Map<string, string[]>; details: Map<string, Map<string, string>> } {
  const out = new Map<string, string[]>();
  const details = new Map<string, Map<string, string>>();
  // Unqualified names: the default schema's table first (`public`, or none).
  const sorted = [...tables].sort((a, b) => Number(!!a.schema && a.schema !== "public") - Number(!!b.schema && b.schema !== "public"));
  for (const t of sorted) {
    const name = t.name.toLowerCase();
    const noted = notes?.table(t.schema ?? null, t.name)?.columns;
    const d = noted?.length ? new Map(noted.map((n) => [n.name, shortNote(n.summary)])) : null;
    if (!out.has(name)) {
      out.set(name, t.columns);
      if (d) details.set(name, d);
    }
    if (t.schema) {
      out.set(`${t.schema.toLowerCase()}.${name}`, t.columns);
      if (d) details.set(`${t.schema.toLowerCase()}.${name}`, d);
    }
  }
  return { tables: out, details };
}

function scopeCompletions(data: () => ScopeData) {
  return (ctx: CompletionContext): CompletionResult | null => {
    // Cheap test first: only right after `qualifier.` (and a partial name).
    if (!/[\p{L}\p{N}_$"`\]]\.[\p{L}\p{N}_$]*$/u.test(ctx.state.sliceDoc(Math.max(0, ctx.pos - 200), ctx.pos))) return null;
    const st = currentStatement(ctx.state);
    if (!st || ctx.pos < st.from) return null;
    const { kind, tables, details } = data();
    const text = ctx.state.sliceDoc(st.from, Math.max(st.to, ctx.pos));
    // Notes of the tables looked up: a noted column must carry the same detail as the schema
    // completion's, or the two entries are not merged and it shows twice.
    const noted = new Map<string, string>();
    const r = scopeCompletion(text, ctx.pos - st.from, dialectOf(kind), (parts) => {
      const key = parts.join(".").toLowerCase();
      for (const [c, d] of details.get(key) ?? []) noted.set(c, d);
      return tables.get(key) ?? null;
    });
    if (!r) return null;
    const plain = kind === "postgres" ? /^[a-z_][a-z_\d]*$/ : /^[a-z_][a-z_\d]*$/i;
    const style = kind === "mysql" ? "mysql" : "ansi";
    return {
      from: st.from + r.from,
      // Same shape as the schema completion's columns, so a table's columns are not listed twice.
      options: r.columns.map((c) => ({ label: c, type: "property", detail: noted.get(c), apply: plain.test(c) ? undefined : quoteIdent(c, style) })),
      validFor: /^[\p{L}\p{N}_$]*$/u,
    };
  };
}

function scopeExtension(data: () => ScopeData) {
  const source = scopeCompletions(data);
  return EditorState.languageData.of(() => [{ autocomplete: source }]);
}

/**
 * The JOIN completion source, and opening the list right after `JOIN ` / `ON ` is typed when
 * it has something to offer (a typed space does not open completions by itself).
 */
function joinExtensions(data: () => JoinData) {
  const source = joinCompletions(data);
  return [
    EditorState.languageData.of(() => [{ autocomplete: source }]),
    EditorView.updateListener.of((u) => {
      if (!u.docChanged || !u.transactions.some((tr) => tr.isUserEvent("input.type"))) return;
      const pos = u.state.selection.main.head;
      if (u.state.sliceDoc(pos - 1, pos) !== " ") return;
      const word = u.state.sliceDoc(Math.max(0, pos - 6), pos - 1);
      if (!/(^|[\s)])(join|on)$/i.test(word)) return;
      if (source(new CompletionContext(u.state, pos, true))) startCompletion(u.view);
    }),
  ];
}

export interface RunRequest {
  statements: { sql: string; from: number }[];
}

export interface SqlEditorHandle {
  /** Statements to run: the selection (split), or the statement at the cursor. */
  collect: () => RunRequest;
  /** Every statement of the document. */
  collectAll: () => RunRequest;
  /** The selection, else the statement at the cursor (to save as a favorite). */
  currentText: () => string;
  /** Replaces the selection (or inserts at the cursor) and focuses the editor. */
  insert: (text: string) => void;
  /** ⌥⌘L: formats the selection, else the whole text (statement by statement). */
  format: () => Promise<void>;
  focus: () => void;
  /** Underlines the error token; with `move`, also puts the cursor there. */
  revealError: (offset: number | null, move?: boolean) => void;
  /** What the AI helpers read: the document, the selection, the statement at the cursor. */
  aiContext: () => EditorContext;
  /** Shows an AI suggestion as a diff (nothing changes until 接受). */
  propose: (p: import("@/components/ai/aiDiff").Proposal) => Promise<void>;
  /** Drops the suggestion shown, if any. */
  clearProposal: () => void;
  /** Selects [from, to) and scrolls it into view (核对 findings). */
  select: (from: number, to: number) => void;
  /** Every statement, without flashing them (核对). */
  statements: () => { sql: string; from: number }[];
}

export interface EditorContext {
  doc: string;
  selection: { from: number; to: number; text: string };
  statement: { from: number; to: number; text: string } | null;
}

/** The AI diff extension, loaded on first use. */
const aiDiffModule = () => import("@/components/ai/aiDiff");

/** Shared by the SQL and the Mongo editor. */
export async function proposeIn(v: EditorView, compartment: Compartment, p: import("@/components/ai/aiDiff").Proposal) {
  const m = await aiDiffModule();
  const effects: StateEffect<unknown>[] = [];
  // The compartment starts as `[]` (truthy): ask the state whether the field is there.
  if (!m.aiDiffLoaded(v.state)) effects.push(compartment.reconfigure(m.aiDiff()) as StateEffect<unknown>);
  v.dispatch({ effects });
  v.dispatch({ effects: m.setProposal.of(p), scrollIntoView: false });
  // The suggestion (its 接受 / 拒绝 bar on top) sits below the line `to` ends in: keep room
  // for the bar and the first lines of it.
  const at = v.state.doc.lineAt(Math.min(p.to, v.state.doc.length)).to;
  v.dispatch({ effects: EditorView.scrollIntoView(at, { y: "nearest", yMargin: 4 * v.defaultLineHeight }) });
}

export function clearProposalIn(v: EditorView) {
  void aiDiffModule().then((m) => {
    if (m.aiDiffLoaded(v.state)) v.dispatch({ effects: m.setProposal.of(null) });
  });
}

export function selectIn(v: EditorView, from: number, to: number) {
  const len = v.state.doc.length;
  const a = Math.max(0, Math.min(from, len));
  const b = Math.max(a, Math.min(to, len));
  v.dispatch({ selection: EditorSelection.range(a, b), effects: EditorView.scrollIntoView(a, { y: "center" }) });
  v.focus();
}

interface Props {
  value: string;
  kind: DbKind;
  tables: CompletionTable[];
  /** The database's notes: column meanings in the completion list. */
  notes?: BriefIndex | null;
  /** Foreign keys and virtual relations, for JOIN completion. */
  links?: TableLink[];
  onChange: (value: string) => void;
  onRun: () => void;
  onRunAll: () => void;
  autoFocus?: boolean;
  /** 1.17.0: where the cursor starts (a restored tab), and where it moves to. */
  cursor?: { anchor: number; head: number };
  onCursor?: (c: { anchor: number; head: number }) => void;
}

export const SqlEditor = forwardRef<SqlEditorHandle, Props>(function SqlEditor(
  { value, kind, tables, notes, links = [], onChange, onRun, onRunAll, autoFocus, cursor, onCursor },
  ref,
) {
  const joinData = useRef<JoinData>({ links, kind });
  joinData.current = { links, kind };
  const tableMap = useMemo(() => tableIndex(tables, notes), [tables, notes]);
  const scopeData = useRef<ScopeData>({ kind, ...tableMap });
  scopeData.current = { kind, ...tableMap };
  const host = useRef<HTMLDivElement>(null);
  const view = useRef<EditorView | null>(null);
  const lang = useRef(new Compartment());
  const dialect = useRef(new Compartment());
  const ai = useRef(new Compartment());
  const onChangeRef = useRef(onChange);
  const onCursorRef = useRef(onCursor);
  onCursorRef.current = onCursor;
  const onRunRef = useRef(onRun);
  const onRunAllRef = useRef(onRunAll);
  onChangeRef.current = onChange;
  onRunRef.current = onRun;
  onRunAllRef.current = onRunAll;

  useEffect(() => {
    const v = new EditorView({
      parent: host.current!,
      state: EditorState.create({
        doc: value,
        selection: startSelection(value, cursor),
        extensions: [
          lineNumbers(),
          highlightActiveLineGutter(),
          history(),
          drawSelection(),
          multiCursor(),
          indentOnInput(),
          bracketMatching(),
          closeBrackets(),
          autocompletion({ activateOnTyping: true, icons: false }),
          highlightActiveLine(),
          highlightSelectionMatches(),
          syntaxHighlighting(highlight),
          marksField,
          dialect.current.of(dialectFacet.of(dialectOf(kind))),
          statementsField,
          currentField,
          placeholder(tr("editor.typeSQLRunsStatementCursor")),
          EditorState.tabSize.of(2),
          EditorView.lineWrapping,
          lang.current.of(sql(completionConfig(kind, tables, notes))),
          joinExtensions(() => joinData.current),
          scopeExtension(() => scopeData.current),
          ai.current.of([]),
          Prec.highest(
            keymap.of([
              {
                key: "Mod-Enter",
                preventDefault: true,
                run: () => {
                  onRunRef.current();
                  return true;
                },
              },
              {
                key: "Shift-Mod-Enter",
                preventDefault: true,
                run: () => {
                  onRunAllRef.current();
                  return true;
                },
              },
            ]),
          ),
          keymap.of([
            ...closeBracketsKeymap,
            ...defaultKeymap,
            ...searchKeymap,
            ...historyKeymap,
            ...completionKeymap,
            ...windowsCompletionKeys,
            indentWithTab,
          ]),
          EditorView.updateListener.of((u) => {
            if (u.docChanged) onChangeRef.current(u.state.doc.toString());
            if (u.selectionSet || u.docChanged) onCursorRef.current?.({ anchor: u.state.selection.main.anchor, head: u.state.selection.main.head });
          }),
          EditorView.contentAttributes.of({ spellcheck: "false", autocorrect: "off", autocapitalize: "off" }),
        ],
      }),
    });
    view.current = v;
    if (autoFocus) v.focus();
    const unregister = registerEditorCommands(v);
    return () => {
      unregister();
      v.destroy();
    };
    // The editor is created once; later prop changes go through effects below.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    view.current?.dispatch({ effects: lang.current.reconfigure(sql(completionConfig(kind, tables, notes))) });
  }, [kind, tables, notes]);

  useEffect(() => {
    view.current?.dispatch({ effects: dialect.current.reconfigure(dialectFacet.of(dialectOf(kind))) });
  }, [kind]);

  // External value changes (e.g. tab restored) — skip when it is our own edit.
  useEffect(() => {
    const v = view.current;
    if (v && v.state.doc.toString() !== value) {
      v.dispatch({ changes: { from: 0, to: v.state.doc.length, insert: value } });
    }
  }, [value]);

  /** Flashes what is about to run and clears the previous error mark. */
  const flash = (v: EditorView, statements: { from: number; to: number }[]) => {
    if (statements.length === 0) return;
    const from = statements[0].from;
    const to = statements[statements.length - 1].to;
    v.dispatch({ effects: [flashEffect.of({ from, to }), errorEffect.of(null)] });
    window.setTimeout(() => v.dispatch({ effects: flashEffect.of(null) }), 350);
  };

  useImperativeHandle(ref, () => ({
    collect: () => {
      const v = view.current;
      if (!v) return { statements: [] };
      // Runs usually come from the menu accelerator, which bypasses the editor keymap.
      closeCompletion(v);
      const { state } = v;
      const sel = state.selection.main;
      const d = state.facet(dialectFacet);
      let statements: { sql: string; from: number; to: number }[];
      if (!sel.empty) {
        // A selection inside a DELIMITER block is split with that block's delimiter.
        const text = state.sliceDoc(sel.from, sel.to);
        const delimiter = delimiterAt(state.doc.toString(), sel.from, d);
        statements = splitStatements(text, { dialect: d, delimiter }).map((s) => ({
          sql: s.text,
          from: sel.from + s.from,
          to: sel.from + s.to,
        }));
      } else {
        const s = currentStatement(state);
        statements = s ? [{ sql: s.text, from: s.from, to: s.to }] : [];
      }
      flash(v, statements);
      return { statements: statements.map(({ sql, from }) => ({ sql, from })) };
    },
    collectAll: () => {
      const v = view.current;
      if (!v) return { statements: [] };
      closeCompletion(v);
      const statements = allStatements(v.state);
      flash(v, statements);
      return { statements: statements.map((s) => ({ sql: s.text, from: s.from })) };
    },
    currentText: () => {
      const v = view.current;
      if (!v) return "";
      const sel = v.state.selection.main;
      if (!sel.empty) return v.state.sliceDoc(sel.from, sel.to).trim();
      return currentStatement(v.state)?.text ?? "";
    },
    insert: (text) => {
      const v = view.current;
      if (!v) return;
      const sel = v.state.selection.main;
      // On an empty line insert as is; elsewhere on a line of its own.
      const line = v.state.doc.lineAt(sel.from);
      const before = sel.empty && line.text.trim() !== "" ? (sel.from === line.to ? "\n" : "") : "";
      const insert = before + text;
      v.dispatch({
        changes: { from: sel.from, to: sel.to, insert },
        selection: EditorSelection.range(sel.from + before.length, sel.from + insert.length),
        scrollIntoView: true,
      });
      v.focus();
    },
    format: async () => {
      const { formatSql } = await import("@/lib/format");
      const v = view.current;
      if (!v) return;
      const { state } = v;
      const sel = state.selection.main;
      const d = state.facet(dialectFacet);
      const from = sel.empty ? 0 : sel.from;
      const to = sel.empty ? state.doc.length : sel.to;
      const text = state.sliceDoc(from, to);
      const { text: formatted } = formatSql(text, d, delimiterAt(state.doc.toString(), from, d));
      if (formatted !== text) {
        v.dispatch({
          changes: { from, to, insert: formatted },
          selection: sel.empty ? undefined : EditorSelection.range(from, from + formatted.length),
          scrollIntoView: true,
          userEvent: "format",
        });
      }
      v.focus();
    },
    focus: () => view.current?.focus(),
    revealError: (offset, move = false) => {
      const v = view.current;
      if (!v) return;
      if (offset === null || offset < 0 || offset > v.state.doc.length) {
        v.dispatch({ effects: errorEffect.of(null) });
        return;
      }
      const word = v.state.wordAt(offset);
      const to = word?.to ?? Math.min(offset + 1, v.state.doc.length);
      const effects = [errorEffect.of({ from: word?.from ?? offset, to })];
      if (!move) {
        v.dispatch({ effects });
        return;
      }
      v.dispatch({
        selection: EditorSelection.cursor(offset),
        effects: [...effects, EditorView.scrollIntoView(offset, { y: "center" })],
      });
      v.focus();
    },
    aiContext: () => {
      const v = view.current;
      if (!v) return { doc: "", selection: { from: 0, to: 0, text: "" }, statement: null };
      const { state } = v;
      const sel = state.selection.main;
      const st = currentStatement(state);
      return {
        doc: state.doc.toString(),
        selection: { from: sel.from, to: sel.to, text: state.sliceDoc(sel.from, sel.to) },
        statement: st ? { from: st.from, to: st.to, text: st.text } : null,
      };
    },
    propose: async (p) => {
      if (view.current) await proposeIn(view.current, ai.current, p);
    },
    clearProposal: () => {
      if (view.current) clearProposalIn(view.current);
    },
    select: (from, to) => {
      if (view.current) selectIn(view.current, from, to);
    },
    statements: () => {
      const v = view.current;
      if (!v) return [];
      return allStatements(v.state).map((s) => ({ sql: s.text, from: s.from }));
    },
  }));

  return <div ref={host} className="h-full min-h-0 overflow-hidden" />;
});

/** A kept cursor inside the text (it may have changed length since). */
function startSelection(doc: string, c?: { anchor: number; head: number }): EditorSelection | undefined {
  if (!c) return undefined;
  const clamp = (n: number) => Math.max(0, Math.min(doc.length, Math.floor(n)));
  return EditorSelection.single(clamp(c.anchor), clamp(c.head));
}
