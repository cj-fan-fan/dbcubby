import { autocompletion, closeBrackets, closeBracketsKeymap, closeCompletion, completionKeymap } from "@codemirror/autocomplete";
import { defaultKeymap, history, historyKeymap, indentWithTab } from "@codemirror/commands";
import { javascript, javascriptLanguage } from "@codemirror/lang-javascript";
import { bracketMatching, indentOnInput, syntaxHighlighting } from "@codemirror/language";
import { highlightSelectionMatches, searchKeymap } from "@codemirror/search";
import { Compartment, EditorSelection, EditorState, Prec } from "@codemirror/state";
import {
  drawSelection,
  EditorView,
  highlightActiveLine,
  highlightActiveLineGutter,
  keymap,
  lineNumbers,
  placeholder,
} from "@codemirror/view";
import { forwardRef, useEffect, useImperativeHandle, useRef } from "react";

import { mongoCompletion, mongoStatementAt, splitMongo } from "@/lib/mongo";

import {
  clearProposalIn,
  type EditorContext,
  errorEffect,
  flashEffect,
  highlight,
  marksField,
  multiCursor,
  proposeIn,
  registerEditorCommands,
  selectIn,
  windowsCompletionKeys,
} from "./SqlEditor";
import { tr } from "@/i18n";

export interface MongoEditorHandle {
  /** Statements to run: the selection (split), or the statement at the cursor. */
  collect: () => { text: string; from: number }[];
  focus: () => void;
  getText: () => string;
  /** The selection, else the statement at the cursor. */
  currentText: () => string;
  /** Replaces the selection (or inserts at the cursor). */
  insert: (text: string) => void;
  revealError: (offset: number | null, move?: boolean) => void;
  /** AI helpers (1.9.0), as in the SQL editor. */
  aiContext: () => EditorContext;
  propose: (p: import("@/components/ai/aiDiff").Proposal) => Promise<void>;
  clearProposal: () => void;
  select: (from: number, to: number) => void;
}

interface Props {
  value: string;
  onChange?: (value: string) => void;
  /** ⌘↵ */
  onRun: () => void;
  /** "shell": statements and completion; "document": one JSON document to edit. */
  mode?: "shell" | "document";
  /** Collection names for completion after `db.`. */
  collections?: string[];
  autoFocus?: boolean;
  placeholderText?: string;
  /** 1.17.0: where the cursor starts (a restored tab), and where it moves to. */
  cursor?: { anchor: number; head: number };
  onCursor?: (c: { anchor: number; head: number }) => void;
}

/** CodeMirror for MongoDB shell statements and Extended JSON documents. */
export const MongoEditor = forwardRef<MongoEditorHandle, Props>(function MongoEditor(
  { value, onChange, onRun, mode = "shell", collections, autoFocus, placeholderText, cursor, onCursor },
  ref,
) {
  const host = useRef<HTMLDivElement>(null);
  const view = useRef<EditorView | null>(null);
  const ai = useRef(new Compartment());
  const onChangeRef = useRef(onChange);
  const onCursorRef = useRef(onCursor);
  onCursorRef.current = onCursor;
  const onRunRef = useRef(onRun);
  const collectionsRef = useRef(collections ?? []);
  onChangeRef.current = onChange;
  onRunRef.current = onRun;
  collectionsRef.current = collections ?? [];

  useEffect(() => {
    const shell = mode === "shell";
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
          highlightActiveLine(),
          highlightSelectionMatches(),
          syntaxHighlighting(highlight),
          marksField,
          javascript(),
          shell
            ? [
                autocompletion({ activateOnTyping: true, icons: false }),
                javascriptLanguage.data.of({ autocomplete: mongoCompletion(() => collectionsRef.current) }),
              ]
            : [],
          placeholder(
            placeholderText ??
              (shell ? tr("editor.dbOrdersFindSortRuns") : ""),
          ),
          EditorState.tabSize.of(2),
          EditorView.lineWrapping,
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
            ]),
          ),
          keymap.of([
            ...closeBracketsKeymap,
            ...defaultKeymap,
            ...searchKeymap,
            ...historyKeymap,
            ...(shell ? [...completionKeymap, ...windowsCompletionKeys] : []),
            indentWithTab,
          ]),
          EditorView.updateListener.of((u) => {
            if (u.docChanged) onChangeRef.current?.(u.state.doc.toString());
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
    // Created once; value changes from outside go through the effect below.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    const v = view.current;
    if (v && v.state.doc.toString() !== value) {
      v.dispatch({ changes: { from: 0, to: v.state.doc.length, insert: value } });
    }
  }, [value]);

  useImperativeHandle(ref, () => ({
    aiContext: () => {
      const v = view.current;
      if (!v) return { doc: "", selection: { from: 0, to: 0, text: "" }, statement: null };
      const sel = v.state.selection.main;
      const doc = v.state.doc.toString();
      const st = mongoStatementAt(doc, sel.head);
      return {
        doc,
        selection: { from: sel.from, to: sel.to, text: v.state.sliceDoc(sel.from, sel.to) },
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
    collect: () => {
      const v = view.current;
      if (!v) return [];
      closeCompletion(v);
      const { state } = v;
      const sel = state.selection.main;
      let found: { text: string; from: number; to: number }[];
      if (!sel.empty) {
        const text = state.sliceDoc(sel.from, sel.to);
        found = splitMongo(text).map((s) => ({ text: s.text, from: sel.from + s.from, to: sel.from + s.to }));
      } else {
        const s = mongoStatementAt(state.doc.toString(), sel.head);
        found = s ? [{ text: s.text, from: s.from, to: s.to }] : [];
      }
      if (found.length > 0) {
        const from = found[0].from;
        const to = found[found.length - 1].to;
        v.dispatch({ effects: [flashEffect.of({ from, to }), errorEffect.of(null)] });
        window.setTimeout(() => v.dispatch({ effects: flashEffect.of(null) }), 350);
      }
      return found.map(({ text, from }) => ({ text, from }));
    },
    focus: () => view.current?.focus(),
    getText: () => view.current?.state.doc.toString() ?? value,
    currentText: () => {
      const v = view.current;
      if (!v) return "";
      const sel = v.state.selection.main;
      if (!sel.empty) return v.state.sliceDoc(sel.from, sel.to).trim();
      return mongoStatementAt(v.state.doc.toString(), sel.head)?.text ?? "";
    },
    insert: (text) => {
      const v = view.current;
      if (!v) return;
      const sel = v.state.selection.main;
      const line = v.state.doc.lineAt(sel.from);
      const before = sel.empty && line.text.trim() !== "" && sel.from === line.to ? "\n" : "";
      const insert = before + text;
      v.dispatch({
        changes: { from: sel.from, to: sel.to, insert },
        selection: EditorSelection.range(sel.from + before.length, sel.from + insert.length),
        scrollIntoView: true,
      });
      v.focus();
    },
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
  }));

  return <div ref={host} className="h-full min-h-0 overflow-hidden" />;
});

/** A kept cursor inside the text (it may have changed length since). */
function startSelection(doc: string, c?: { anchor: number; head: number }): EditorSelection | undefined {
  if (!c) return undefined;
  const clamp = (n: number) => Math.max(0, Math.min(doc.length, Math.floor(n)));
  return EditorSelection.single(clamp(c.anchor), clamp(c.head));
}
