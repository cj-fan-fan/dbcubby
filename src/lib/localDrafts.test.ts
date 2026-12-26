import { describe, expect, it } from "vitest";
import { localDrafts, markDraft } from "./localDrafts";

describe("local drafts", () => {
  it("lists unsaved edits until they are saved", () => {
    expect(localDrafts()).toEqual([]);
    markDraft("a", "the notes on orders");
    markDraft("b", "the value of k1");
    markDraft("c", "the notes on orders");
    expect(localDrafts()).toEqual(["the notes on orders", "the value of k1"]);
    markDraft("a", null);
    markDraft("c", null);
    expect(localDrafts()).toEqual(["the value of k1"]);
    markDraft("b", null);
    expect(localDrafts()).toEqual([]);
  });
});
