import { Compartment, EditorState } from "@codemirror/state";
import { type DecorationSet, EditorView } from "@codemirror/view";
import { describe, expect, it } from "vitest";
import { aiDiff, aiDiffLoaded, setProposal } from "./aiDiff";

describe("aiDiff", () => {
  it("is not loaded while its compartment holds the empty placeholder", () => {
    const c = new Compartment();
    let state = EditorState.create({ doc: "", extensions: [c.of([])] });
    // The placeholder is `[]`, which is truthy: checking `c.get(state)` would skip loading.
    expect(c.get(state)).toEqual([]);
    expect(aiDiffLoaded(state)).toBe(false);
    state = state.update({ effects: c.reconfigure(aiDiff()) }).state;
    expect(aiDiffLoaded(state)).toBe(true);
    state = state.update({ effects: setProposal.of({ from: 0, to: 0, text: "SELECT 1" }) }).state;
    expect(aiDiffLoaded(state)).toBe(true);
  });

  it("puts the suggestion below the whole line the replaced text ends in", () => {
    let state = EditorState.create({ doc: "SELECT 1\nLIMIT 20;\n-- next", extensions: [aiDiff()] });
    // Replaces up to the `;`, which stays: the suggestion goes after it, not between.
    state = state.update({ effects: setProposal.of({ from: 0, to: 17, text: "SELECT 2\nLIMIT 5" }) }).state;
    const widgets: number[] = [];
    for (const d of state.facet(EditorView.decorations)) {
      if (typeof d === "function") continue;
      (d as DecorationSet).between(0, state.doc.length, (from, _to, v) => {
        if (v.spec.widget) widgets.push(from);
      });
    }
    expect(widgets).toEqual([18]);
  });
});
