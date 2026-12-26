import { describe, expect, it } from "vitest";

import {
  addDocs,
  applySavedDocs,
  bsonType,
  buildDocChanges,
  dateIso,
  deleteDocs,
  describeDoc,
  docEditCount,
  editedDoc,
  editText,
  forceDoc,
  idKey,
  NO_DOC_EDITS,
  parsedDoc,
  parseTyped,
  replaceDoc,
  revertDocs,
  sameValue,
  setField,
  setInsertField,
  undeleteDocs,
  UNSET,
  withoutApplied,
} from "./docEdit";
import { compact, type JVal, parseJson } from "./ejson";

const A = `{"_id":{"$oid":"64b7f0c2a1b2c3d4e5f60718"},"name":"Ann","n":{"$numberLong":"30"},"d":10.0,"i":5,"tags":["a"],"addr":{"city":"X"}}`;
const B = `{"_id":2,"name":"Bob"}`;
const idA = `{"$oid":"64b7f0c2a1b2c3d4e5f60718"}`;

const typed = (type: Parameters<typeof parseTyped>[0], text: string) => {
  const r = parseTyped(type, text);
  if ("error" in r) throw new Error(r.error);
  return r.value;
};

describe("typed values", () => {
  it("keeps each BSON type", () => {
    expect(compact(typed("long", "31"))).toBe(`{"$numberLong":"31"}`);
    expect(compact(typed("long", "9223372036854775807"))).toBe(`{"$numberLong":"9223372036854775807"}`);
    expect(compact(typed("int", "-7"))).toBe("-7");
    expect(compact(typed("double", "5"))).toBe("5.0");
    expect(compact(typed("double", "1e21"))).toBe("1e+21");
    expect(compact(typed("double", "-Infinity"))).toBe(`{"$numberDouble":"-Infinity"}`);
    expect(compact(typed("decimal", "19.990"))).toBe(`{"$numberDecimal":"19.990"}`);
    expect(compact(typed("bool", "TRUE"))).toBe("true");
    expect(compact(typed("objectId", "64B7F0C2A1B2C3D4E5F60718"))).toBe(`{"$oid":"64b7f0c2a1b2c3d4e5f60718"}`);
    expect(compact(typed("date", "2024-05-01"))).toBe(`{"$date":"2024-05-01T00:00:00Z"}`);
    expect(compact(typed("string", " 42 "))).toBe(`" 42 "`);
    expect(compact(typed("null", "whatever"))).toBe("null");
  });

  it("says what is wrong", () => {
    expect(parseTyped("int", "2147483648")).toHaveProperty("error");
    expect(parseTyped("int", "1.5")).toHaveProperty("error");
    expect(parseTyped("long", "9223372036854775808")).toHaveProperty("error");
    expect(parseTyped("double", "abc")).toHaveProperty("error");
    expect(parseTyped("decimal", "1".repeat(35))).toHaveProperty("error");
    expect(parseTyped("objectId", "xyz")).toHaveProperty("error");
    expect(parseTyped("date", "2024-02-31")).toHaveProperty("error");
    expect(parseTyped("bool", "yes")).toHaveProperty("error");
  });

  it("reads dates like the shell (UTC unless a zone is given)", () => {
    expect(dateIso("2024-05-01 08:30")).toBe("2024-05-01T08:30:00Z");
    expect(dateIso("2024-05-01T08:30:00.5+08:00")).toBe("2024-05-01T00:30:00.500Z");
    expect(dateIso("2024-05-01T08:30:00.123Z")).toBe("2024-05-01T08:30:00.123Z");
    expect(dateIso("May 1")).toBeNull();
  });

  it("knows the type of loaded values and their editor text", () => {
    const doc = parseJson(A);
    const f = (k: string) => (doc.t === "obj" ? doc.entries.find(([x]) => x === k)![1] : doc);
    expect(bsonType(f("n"))).toBe("long");
    expect(bsonType(f("d"))).toBe("double");
    expect(bsonType(f("i"))).toBe("int");
    expect(bsonType(f("_id"))).toBe("objectId");
    expect(bsonType(f("tags"))).toBe("array");
    expect(bsonType(f("addr"))).toBe("object");
    expect(editText(f("n"))).toBe("30");
    expect(editText(f("_id"))).toBe("64b7f0c2a1b2c3d4e5f60718");
    expect(sameValue(f("d"), typed("double", "10"))).toBe(true);
    expect(sameValue(f("i"), typed("double", "5"))).toBe(false);
  });
});

describe("pending edits", () => {
  it("records changed top-level fields and drops changes back to the original", () => {
    let e = setField(NO_DOC_EDITS, A, "n", typed("long", "31"));
    e = setField(e, A, "name", { t: "str", v: "Anna" });
    expect(docEditCount(e)).toBe(2);
    e = setField(e, A, "name", { t: "str", v: "Ann" });
    expect(docEditCount(e)).toBe(1);
    // Same number, other type: a change.
    e = setField(e, A, "i", typed("double", "5"));
    expect(docEditCount(e)).toBe(2);
    e = setField(e, A, "i", typed("int", "5"));
    e = setField(e, A, "n", typed("long", "30"));
    expect(e.updates).toEqual({});
    // _id cannot be set here.
    expect(setField(NO_DOC_EDITS, A, "_id", { t: "num", raw: "1" })).toBe(NO_DOC_EDITS);
  });

  it("adds and removes fields", () => {
    let e = setField(NO_DOC_EDITS, A, "extra", { t: "bool", v: true });
    e = setField(e, A, "tags", UNSET);
    const doc = editedDoc(parseJson(A), e.updates[idA]);
    expect(compact(doc)).toBe(
      `{"_id":{"$oid":"64b7f0c2a1b2c3d4e5f60718"},"name":"Ann","n":{"$numberLong":"30"},"d":10.0,"i":5,"addr":{"city":"X"},"extra":true}`,
    );
    // Removing a field that was not there is nothing.
    expect(setField(NO_DOC_EDITS, A, "missing", UNSET)).toEqual(NO_DOC_EDITS);
  });

  it("turns a whole edited document into field changes", () => {
    const next = parseJson(
      `{"_id":{"$oid":"64b7f0c2a1b2c3d4e5f60718"},"n":{"$numberLong":"30"},"name":"Ann","d":10.0,"i":6,"addr":{"city":"Y"},"new":[1]}`,
    );
    const e = replaceDoc(NO_DOC_EDITS, A, next);
    // Order alone is not a change; tags removed, i, addr and new changed.
    expect(Object.keys(e.updates[idA].fields).sort()).toEqual(["addr", "i", "new", "tags"]);
    expect(e.updates[idA].fields.tags).toBe(UNSET);
    expect(() => replaceDoc(NO_DOC_EDITS, A, parseJson(`{"_id":1}`))).toThrow(/_id/);
    expect(() => replaceDoc(NO_DOC_EDITS, A, parseJson(`{"name":"x"}`))).toThrow(/_id/);
  });

  it("builds the save: updates with the document as loaded, inserts, deletes", () => {
    let e = setField(NO_DOC_EDITS, A, "n", typed("long", "31"));
    e = setField(e, B, "name", { t: "str", v: "Bo" });
    const added = addDocs(e, [{ t: "obj", entries: [["x", { t: "num", raw: "1" }]] }]);
    e = setInsertField(added.edits, added.ids[0], "y", typed("long", "2"));
    e = deleteDocs(e, [B]);
    const { changes, refs } = buildDocChanges(e);
    // B is deleted: its update is not sent.
    expect(changes).toEqual([
      {
        op: "update",
        original: A,
        edited: `{"_id":{"$oid":"64b7f0c2a1b2c3d4e5f60718"},"name":"Ann","n":{"$numberLong":"31"},"d":10.0,"i":5,"tags":["a"],"addr":{"city":"X"}}`,
        force: false,
      },
      { op: "insert", doc: `{"x":1,"y":{"$numberLong":"2"}}` },
      { op: "delete", original: B },
    ]);
    expect(refs.map((r) => r.op)).toEqual(["update", "insert", "delete"]);
    expect(describeDoc(e, refs[0])).toBe(`修改的文档（_id: ObjectId("64b7f0c2a1b2c3d4e5f60718")）`);
    expect(describeDoc(e, refs[1])).toBe("新增的第 1 份文档");
    expect(docEditCount(e)).toBe(3);
    // Undelete brings B's update back.
    expect(buildDocChanges(undeleteDocs(e, ["2"])).changes.map((c) => c.op)).toEqual(["update", "update", "insert"]);
    expect(docEditCount(revertDocs(e, ["2", added.ids[0]]))).toBe(1);
    expect(forceDoc(e, idA).updates[idA].force).toBe(true);
  });

  it("applies a save to the loaded documents and to the pending edits", () => {
    let e = setField(NO_DOC_EDITS, A, "n", typed("long", "31"));
    e = deleteDocs(e, [B]);
    e = addDocs(e, [{ t: "obj", entries: [] }]).edits;
    const { refs } = buildDocChanges(e);
    const savedA = A.replace(`"30"`, `"31"`);
    const applied = [
      { change: 0, op: "update" as const, doc: savedA },
      { change: 1, op: "insert" as const, doc: `{"_id":3}` },
      { change: 2, op: "delete" as const, doc: null },
    ];
    expect(applySavedDocs([A, B], refs, applied)).toEqual([savedA, `{"_id":3}`]);
    expect(withoutApplied(e, refs, applied)).toEqual(NO_DOC_EDITS);
    // Partly applied: the rest stays pending.
    expect(docEditCount(withoutApplied(e, refs, applied.slice(0, 1)))).toBe(2);
  });

  it("keeps a projected row projected after its save", () => {
    const shown = `{"_id":7,"name":"a"}`;
    let e = setField(NO_DOC_EDITS, shown, "name", { t: "str", v: "b" });
    e = setField(e, shown, "tag", { t: "str", v: "x" });
    const { refs } = buildDocChanges(e);
    const reread = `{"_id":7,"name":"b","secret":1,"tag":"x"}`;
    const applied = [{ change: 0, op: "update" as const, doc: reread }];
    expect(applySavedDocs([shown], refs, applied, e)).toEqual([`{"_id":7,"name":"b","tag":"x"}`]);
    // Without the edits (a page that shows whole documents) the saved document is taken as is.
    expect(applySavedDocs([shown], refs, applied)).toEqual([reread]);
  });

  it("keys documents by their _id", () => {
    expect(idKey(parsedDoc(B))).toBe("2");
    expect(idKey(parseJson(`{"x":1}`) as JVal)).toBeNull();
  });
});
