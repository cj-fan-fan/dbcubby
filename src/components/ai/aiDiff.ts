// An AI suggestion shown in the editor as a diff (1.9.0): the text it would replace is struck
// through in red, the new text sits below it in green with 接受 / 拒绝. Nothing changes until
// 接受, which applies it as one undoable edit. Editing inside the replaced text, or the
// document being replaced, drops the suggestion. Loaded with the AI views.
import { EditorSelection, type EditorState, StateEffect, StateField, type Extension } from "@codemirror/state";
import { Decoration, type DecorationSet, EditorView, WidgetType } from "@codemirror/view";
import { tr } from "@/i18n";

export interface Proposal {
  from: number;
  to: number;
  text: string;
  /** Called once: accepted (with where the new text now is) or rejected / dropped. */
  onDone?: (accepted: boolean, range?: { from: number; to: number }) => void;
}

export const setProposal = StateEffect.define<Proposal | null>();

interface Shown extends Proposal {
  id: number;
}

let nextId = 1;

class ProposalWidget extends WidgetType {
  constructor(
    readonly p: Shown,
    readonly replacing: boolean,
  ) {
    super();
  }
  eq(o: ProposalWidget) {
    return o.p.id === this.p.id && o.p.from === this.p.from && o.p.to === this.p.to;
  }
  toDOM(view: EditorView) {
    const box = document.createElement("div");
    box.className = "cm-ai-proposal";
    box.setAttribute("data-ai-proposal", "");
    const code = document.createElement("pre");
    code.className = "cm-ai-added";
    code.textContent = this.p.text;
    const bar = document.createElement("div");
    bar.className = "cm-ai-bar";
    const label = document.createElement("span");
    label.className = "cm-ai-label";
    label.textContent = this.replacing ? tr("ai.aiSuggestsReplacingStruckOut") : tr("ai.aiSuggestsInserting");
    const accept = document.createElement("button");
    accept.className = "cm-ai-accept";
    accept.textContent = tr("notes.accept");
    accept.title = tr("ai.putEditorDoesntRun");
    accept.onmousedown = (e) => e.preventDefault();
    accept.onclick = () => acceptProposal(view);
    const reject = document.createElement("button");
    reject.className = "cm-ai-reject";
    reject.textContent = tr("notes.reject");
    reject.onmousedown = (e) => e.preventDefault();
    reject.onclick = () => rejectProposal(view);
    bar.append(label, accept, reject);
    // The bar first: right under the struck text, so 接受 / 拒绝 stay in view in a short pane.
    box.append(bar, code);
    return box;
  }
  ignoreEvent() {
    return true;
  }
}

const proposalField = StateField.define<Shown | null>({
  create: () => null,
  update(p, tr) {
    for (const e of tr.effects) {
      if (e.is(setProposal)) {
        if (p && p !== e.value) queueMicrotask(() => p.onDone?.(false));
        return e.value ? { ...e.value, id: nextId++ } : null;
      }
    }
    if (!p || !tr.docChanged) return p;
    // An edit inside the text it replaces makes it stale.
    let touched = false;
    tr.changes.iterChangedRanges((fromA, toA) => {
      if (fromA < p.to && toA > p.from) touched = true;
      if (p.from === p.to && fromA <= p.from && toA >= p.from && toA > fromA) touched = true;
    });
    if (touched || tr.isUserEvent("ai.accept")) {
      if (!tr.isUserEvent("ai.accept")) queueMicrotask(() => p.onDone?.(false));
      return null;
    }
    return { ...p, from: tr.changes.mapPos(p.from, 1), to: tr.changes.mapPos(p.to, -1) };
  },
  provide: (f) =>
    EditorView.decorations.compute([f], (state): DecorationSet => {
      const p = state.field(f);
      if (!p) return Decoration.none;
      const deco = [];
      if (p.to > p.from) deco.push(Decoration.mark({ class: "cm-ai-removed" }).range(p.from, p.to));
      // Below the whole line: placed at `to` itself, the rest of a line the range ends inside
      // (a statement's `;`) would show under the suggestion.
      const at = state.doc.lineAt(p.to).to;
      deco.push(Decoration.widget({ widget: new ProposalWidget(p, p.to > p.from), block: true, side: 1 }).range(at));
      return Decoration.set(deco, true);
    }),
});

export function acceptProposal(view: EditorView): boolean {
  const p = view.state.field(proposalField, false);
  if (!p) return false;
  view.dispatch({
    changes: { from: p.from, to: p.to, insert: p.text },
    selection: EditorSelection.range(p.from, p.from + p.text.length),
    scrollIntoView: true,
    userEvent: "ai.accept",
  });
  view.focus();
  p.onDone?.(true, { from: p.from, to: p.from + p.text.length });
  return true;
}

export function rejectProposal(view: EditorView): boolean {
  const p = view.state.field(proposalField, false);
  if (!p) return false;
  // The field tells `onDone` (it does so whenever a suggestion goes away unaccepted).
  view.dispatch({ effects: setProposal.of(null) });
  view.focus();
  return true;
}

/** Whether the extension is in the editor yet (a compartment's `[]` placeholder is not). */
export function aiDiffLoaded(state: EditorState): boolean {
  return state.field(proposalField, false) !== undefined;
}

export function hasProposal(view: EditorView): boolean {
  return !!view.state.field(proposalField, false);
}

const theme = EditorView.baseTheme({
  ".cm-ai-removed": {
    backgroundColor: "color-mix(in srgb, var(--destructive, #e5484d) 18%, transparent)",
    textDecoration: "line-through",
    textDecorationColor: "color-mix(in srgb, var(--destructive, #e5484d) 70%, transparent)",
  },
  ".cm-ai-proposal": {
    margin: "2px 0 4px",
    borderLeft: "3px solid var(--success, #30a46c)",
    backgroundColor: "color-mix(in srgb, var(--success, #30a46c) 12%, transparent)",
    borderRadius: "0 4px 4px 0",
  },
  ".cm-ai-added": {
    margin: "0",
    padding: "4px 8px",
    font: "inherit",
    whiteSpace: "pre-wrap",
    color: "inherit",
  },
  ".cm-ai-bar": {
    display: "flex",
    alignItems: "center",
    gap: "6px",
    padding: "4px 8px 0",
    fontFamily: "var(--font-sans, system-ui)",
    fontSize: "11.5px",
  },
  ".cm-ai-label": { opacity: "0.7", marginRight: "auto" },
  ".cm-ai-accept, .cm-ai-reject": {
    border: "1px solid var(--border, #8884)",
    borderRadius: "5px",
    padding: "1px 8px",
    cursor: "pointer",
    background: "var(--background, transparent)",
    color: "inherit",
    font: "inherit",
  },
  ".cm-ai-accept": {
    background: "var(--success, #30a46c)",
    borderColor: "transparent",
    color: "white",
  },
});

/** The extension (put into a compartment of the editor on first use). */
export function aiDiff(): Extension {
  return [proposalField, theme];
}
