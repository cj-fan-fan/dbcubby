// Pending edits of MongoDB documents (collection pages and find results): which top-level
// fields of which documents changed, new documents, deleted ones; the typed values the cell
// editor makes; and the changes a save sends. The backend works out the exact $set /
// $unset paths (down into nested documents) from the document as loaded and as edited.
import { compact, type JVal, parseJson, special } from "./ejson";
import type { DocApplied, DocChange } from "./types";
import { tr } from "@/i18n";

/** A removed field. */
export const UNSET = { t: "unset" } as const;
export type Unset = typeof UNSET;
export type FieldValue = JVal | Unset;

export const isUnset = (v: FieldValue | undefined): v is Unset => v?.t === "unset";

export interface DocUpdate {
  /** The document as loaded (Extended JSON text): the save compares against it. */
  orig: string;
  /** Changed top-level fields: the new value, or UNSET. */
  fields: Record<string, FieldValue>;
  /** Write even if someone changed the document meanwhile (after a conflict). */
  force?: boolean;
}

export interface DocInsert {
  /** Local id of the new document. */
  id: string;
  doc: JVal & { t: "obj" };
}

export interface DocEdits {
  /** By `_id` key (`idKey`). */
  updates: Record<string, DocUpdate>;
  inserts: DocInsert[];
  /** `_id` key → the document as loaded. */
  deletes: Record<string, string>;
}

export const NO_DOC_EDITS: DocEdits = { updates: {}, inserts: [], deletes: {} };

/** What a change of the save refers to: a loaded document (`_id` key) or a new one. */
export type DocRef = { op: "update" | "delete"; id: string } | { op: "insert"; id: string };

export function getField(doc: JVal | undefined, key: string): JVal | undefined {
  return doc?.t === "obj" ? doc.entries.find(([k]) => k === key)?.[1] : undefined;
}

/** Key of a document's `_id` (its compact Extended JSON), `null` without one. */
export function idKey(doc: JVal | undefined): string | null {
  const id = getField(doc, "_id");
  return id ? compact(id) : null;
}

/** Same value and type (numbers by their text: `10` Int32 ≠ `10.0` Double); key order counts. */
export function sameValue(a: FieldValue | undefined, b: FieldValue | undefined): boolean {
  if (a === undefined || b === undefined) return a === b;
  if (isUnset(a) || isUnset(b)) return isUnset(a) && isUnset(b);
  return compact(a) === compact(b);
}

export function docEditCount(e: DocEdits): number {
  let n = e.inserts.length + Object.keys(e.deletes).length;
  for (const [id, u] of Object.entries(e.updates)) if (!(id in e.deletes)) n += Object.keys(u.fields).length;
  return n;
}

export const anyDocEdits = (e: DocEdits) => docEditCount(e) > 0;

const parseCache = new Map<string, JVal>();
/** Parsed document text (small cache: the same texts are parsed on every render). */
export function parsedDoc(text: string): JVal {
  let v = parseCache.get(text);
  if (!v) {
    v = parseJson(text);
    if (parseCache.size > 2000) parseCache.clear();
    parseCache.set(text, v);
  }
  return v;
}

/** The document with the pending field changes applied (changed fields stay in place, new ones last). */
export function editedDoc(orig: JVal, u: DocUpdate | undefined): JVal {
  if (!u || orig.t !== "obj") return orig;
  const entries: [string, JVal][] = [];
  for (const [k, v] of orig.entries) {
    const f = u.fields[k];
    if (f === undefined) entries.push([k, v]);
    else if (!isUnset(f)) entries.push([k, f]);
  }
  for (const [k, f] of Object.entries(u.fields)) {
    if (!isUnset(f) && !orig.entries.some(([ok]) => ok === k)) entries.push([k, f]);
  }
  return { t: "obj", entries };
}

function withUpdate(e: DocEdits, id: string, u: DocUpdate | null): DocEdits {
  const updates = { ...e.updates };
  if (u && (Object.keys(u.fields).length > 0 || u.force)) updates[id] = u;
  else delete updates[id];
  return { ...e, updates };
}

/** Sets (or with UNSET removes) top-level field `key` of the loaded document `origText`. */
export function setField(e: DocEdits, origText: string, key: string, value: FieldValue): DocEdits {
  const orig = parsedDoc(origText);
  const id = idKey(orig);
  if (id === null || key === "_id") return e;
  const cur = e.updates[id] ?? { orig: origText, fields: {} };
  const base = parsedDoc(cur.orig);
  const was = getField(base, key);
  const fields = { ...cur.fields };
  if ((isUnset(value) && was === undefined) || (!isUnset(value) && was !== undefined && sameValue(was, value))) {
    delete fields[key];
  } else {
    fields[key] = value;
  }
  return withUpdate(e, id, { ...cur, fields });
}

/** The whole document edited (JSON view): the changed top-level fields. Throws when `_id` changed. */
export function replaceDoc(e: DocEdits, origText: string, next: JVal): DocEdits {
  const orig = parsedDoc(origText);
  const id = idKey(orig);
  if (id === null) throw new Error(tr("mongo.documentHasNoIdSo"));
  if (next.t !== "obj") throw new Error(tr("mongo.documentMustObject"));
  if (idKey(next) !== id) throw new Error(tr("mongo.idCantChangedDeletedChange"));
  const cur = e.updates[id] ?? { orig: origText, fields: {} };
  const base = parsedDoc(cur.orig);
  const fields: Record<string, FieldValue> = {};
  if (base.t === "obj") {
    for (const [k, v] of base.entries) {
      const nv = getField(next, k);
      if (nv === undefined) fields[k] = UNSET;
      else if (!sameValue(v, nv)) fields[k] = nv;
    }
  }
  for (const [k, v] of next.entries) if (getField(base, k) === undefined) fields[k] = v;
  return withUpdate(e, id, { ...cur, fields });
}

let insertCounter = 0;

/** Adds new documents at the end; returns their local ids. */
export function addDocs(e: DocEdits, docs: (JVal & { t: "obj" })[]): { edits: DocEdits; ids: string[] } {
  const added = docs.map((doc) => ({ id: `new-${++insertCounter}`, doc }));
  return { edits: { ...e, inserts: [...e.inserts, ...added] }, ids: added.map((a) => a.id) };
}

export function setInsertField(e: DocEdits, insertId: string, key: string, value: FieldValue): DocEdits {
  return {
    ...e,
    inserts: e.inserts.map((ins) => {
      if (ins.id !== insertId) return ins;
      const has = ins.doc.entries.some(([k]) => k === key);
      let entries = ins.doc.entries;
      if (isUnset(value)) entries = entries.filter(([k]) => k !== key);
      else if (has) entries = entries.map(([k, v]) => [k, k === key ? value : v] as [string, JVal]);
      else entries = [...entries, [key, value]];
      return { ...ins, doc: { t: "obj", entries } };
    }),
  };
}

export function replaceInsert(e: DocEdits, insertId: string, doc: JVal): DocEdits {
  if (doc.t !== "obj") throw new Error(tr("mongo.documentMustObject"));
  return { ...e, inserts: e.inserts.map((ins) => (ins.id === insertId ? { ...ins, doc } : ins)) };
}

export function removeInserts(e: DocEdits, ids: string[]): DocEdits {
  if (ids.length === 0) return e;
  return { ...e, inserts: e.inserts.filter((i) => !ids.includes(i.id)) };
}

/** Marks loaded documents (their text as loaded) for deletion. */
export function deleteDocs(e: DocEdits, origTexts: string[]): DocEdits {
  const deletes = { ...e.deletes };
  for (const text of origTexts) {
    const id = idKey(parsedDoc(text));
    if (id !== null) deletes[id] = e.updates[id]?.orig ?? text;
  }
  return { ...e, deletes };
}

export function undeleteDocs(e: DocEdits, ids: string[]): DocEdits {
  const deletes = { ...e.deletes };
  for (const id of ids) delete deletes[id];
  return { ...e, deletes };
}

/** Drops every pending change of these documents (`_id` keys or insert ids). */
export function revertDocs(e: DocEdits, ids: string[]): DocEdits {
  const updates = { ...e.updates };
  const deletes = { ...e.deletes };
  for (const id of ids) {
    delete updates[id];
    delete deletes[id];
  }
  return { updates, deletes, inserts: e.inserts.filter((i) => !ids.includes(i.id)) };
}

/** After a conflict: write this document's changes even though it changed meanwhile. */
export function forceDoc(e: DocEdits, id: string): DocEdits {
  const u = e.updates[id];
  return u ? withUpdate(e, id, { ...u, force: true }) : e;
}

/** The changes of a save, in order (updates, inserts, deletes), and what each refers to. */
export function buildDocChanges(e: DocEdits): { changes: DocChange[]; refs: DocRef[] } {
  const changes: DocChange[] = [];
  const refs: DocRef[] = [];
  for (const [id, u] of Object.entries(e.updates)) {
    if (id in e.deletes || Object.keys(u.fields).length === 0) continue;
    changes.push({ op: "update", original: u.orig, edited: compact(editedDoc(parsedDoc(u.orig), u)), force: !!u.force });
    refs.push({ op: "update", id });
  }
  for (const ins of e.inserts) {
    changes.push({ op: "insert", doc: compact(ins.doc) });
    refs.push({ op: "insert", id: ins.id });
  }
  for (const [id, orig] of Object.entries(e.deletes)) {
    changes.push({ op: "delete", original: orig });
    refs.push({ op: "delete", id });
  }
  return { changes, refs };
}

/** Pending edits without the changes that were saved. */
export function withoutApplied(e: DocEdits, refs: DocRef[], applied: DocApplied[]): DocEdits {
  const ids = applied.map((a) => refs[a.change]?.id).filter((x): x is string => !!x);
  return revertDocs(e, ids);
}

/** The loaded documents after a save: updated ones replaced, deleted ones gone, new ones at the end. */
/**
 * The page after a save: saved documents as the server has them now, deleted ones gone, new
 * ones at the end. With `edits` (the edits that were saved), a saved document keeps only the
 * fields the row showed (a projected find stays projected) plus the ones the edit added.
 */
export function applySavedDocs(docs: string[], refs: DocRef[], applied: DocApplied[], edits?: DocEdits): string[] {
  const byId = new Map<string, string | null>();
  const deleted = new Set<string>();
  const added: string[] = [];
  for (const a of applied) {
    const ref = refs[a.change];
    if (!ref) continue;
    if (ref.op === "delete") deleted.add(ref.id);
    else if (ref.op === "update") byId.set(ref.id, a.doc);
    else if (a.doc) added.push(a.doc);
  }
  const out: string[] = [];
  for (const d of docs) {
    let id: string | null = null;
    try {
      id = idKey(parsedDoc(d));
    } catch {
      // Not JSON: kept as is.
    }
    if (id !== null && deleted.has(id)) continue;
    const next = id !== null ? byId.get(id) : undefined;
    out.push(next && id !== null && edits ? shownFields(next, editedDoc(parsedDoc(d), edits.updates[id])) : (next ?? d));
  }
  return out.concat(added);
}

/** `saved` cut down to the fields `shown` has, in the saved order. */
function shownFields(saved: string, shown: JVal): string {
  let doc: JVal;
  try {
    doc = parseJson(saved);
  } catch {
    return saved;
  }
  if (doc.t !== "obj" || shown.t !== "obj") return saved;
  const keep = new Set(shown.entries.map(([k]) => k));
  if (doc.entries.every(([k]) => keep.has(k))) return saved;
  return compact({ t: "obj", entries: doc.entries.filter(([k]) => keep.has(k)) });
}

/** "修改的文档（_id: 1）" for a failed change. */
export function describeDoc(e: DocEdits, ref: DocRef): string {
  if (ref.op === "insert") {
    const i = e.inserts.findIndex((x) => x.id === ref.id);
    return tr("mongo.newDocument", { index: i + 1 });
  }
  return tr("mongo.documentId", { change: ref.op === "delete" ? tr("compare.deleted") : tr("compare.changed"), id: shortId(ref.id) });
}

function shortId(key: string): string {
  try {
    const v = parseJson(key);
    const sp = special(v);
    const text = sp ? sp.shell : compact(v);
    return text.length > 60 ? `${text.slice(0, 60)}…` : text;
  } catch {
    return key;
  }
}

// ---- Typed values ------------------------------------------------------------------------

/** The types the cell editor offers (nested documents and arrays open the JSON editor). */
export type BsonType =
  | "string"
  | "int"
  | "long"
  | "double"
  | "decimal"
  | "bool"
  | "date"
  | "objectId"
  | "null"
  | "object"
  | "array"
  | "other";

export const SCALAR_TYPES: { type: BsonType; label: string }[] = [
  { type: "string", label: "String" },
  { type: "int", label: "Int32" },
  { type: "long", label: "Int64" },
  { type: "double", label: "Double" },
  { type: "decimal", label: "Decimal128" },
  { type: "bool", label: "Boolean" },
  { type: "date", label: "Date" },
  { type: "objectId", label: "ObjectId" },
  { type: "null", label: "Null" },
];

export function bsonType(v: JVal): BsonType {
  const sp = special(v);
  if (sp) {
    switch (sp.kind) {
      case "objectId":
        return "objectId";
      case "date":
        return "date";
      case "long":
        return "long";
      case "decimal":
        return "decimal";
      case "double":
        return "double";
      default:
        return "other";
    }
  }
  switch (v.t) {
    case "str":
      return "string";
    case "num":
      return /[.eE]/.test(v.raw) ? "double" : "int";
    case "bool":
      return "bool";
    case "null":
      return "null";
    case "arr":
      return "array";
    case "obj":
      return "object";
  }
}

/** Text of a value in the cell editor. */
export function editText(v: JVal): string {
  const sp = special(v);
  if (sp) return sp.cell;
  switch (v.t) {
    case "str":
      return v.v;
    case "num":
      return v.raw;
    case "bool":
      return String(v.v);
    case "null":
      return "";
    default:
      return compact(v);
  }
}

const INT32_MIN = -(2n ** 31n);
const INT32_MAX = 2n ** 31n - 1n;
const INT64_MIN = -(2n ** 63n);
const INT64_MAX = 2n ** 63n - 1n;

function bigInt(text: string): bigint | null {
  const t = text.trim();
  if (!/^[+-]?\d+$/.test(t)) return null;
  return BigInt(t);
}

/** A double's JSON text that reads back as a double (`5` → `5.0`). */
export function doubleText(n: number): string {
  const s = String(n);
  return /[.eE]/.test(s) ? s : `${s}.0`;
}

/** Text typed into a cell as a value of `type`, or why it is not one. */
export function parseTyped(type: BsonType, text: string): { value: JVal } | { error: string } {
  const t = text.trim();
  switch (type) {
    case "string":
      return { value: { t: "str", v: text } };
    case "int": {
      const n = bigInt(t);
      if (n === null) return { error: tr("mongo.int32MustWholeNumber") };
      if (n < INT32_MIN || n > INT32_MAX) return { error: tr("mongo.outInt32") };
      return { value: { t: "num", raw: n.toString() } };
    }
    case "long": {
      const n = bigInt(t);
      if (n === null) return { error: tr("mongo.int64MustWholeNumber") };
      if (n < INT64_MIN || n > INT64_MAX) return { error: tr("mongo.outInt64Range") };
      return { value: { t: "obj", entries: [["$numberLong", { t: "str", v: n.toString() }]] } };
    }
    case "double": {
      if (/^[+-]?(Infinity|NaN)$/.test(t)) {
        return { value: { t: "obj", entries: [["$numberDouble", { t: "str", v: t.replace(/^\+/, "") }]] } };
      }
      if (!/^[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?$/.test(t)) return { error: tr("mongo.doubleMustNumberEG") };
      const n = Number(t);
      if (!Number.isFinite(n)) return { error: tr("mongo.outDoubleRange") };
      return { value: { t: "num", raw: doubleText(n) } };
    }
    case "decimal": {
      if (!/^[+-]?((\d+\.?\d*|\.\d+)([eE][+-]?\d+)?|Infinity|NaN)$/.test(t)) {
        return { error: tr("mongo.decimal128MustNumberEG") };
      }
      if (t.replace(/^[+-]/, "").replace(/[eE].*$/, "").replace(".", "").replace(/^0+/, "").length > 34) {
        return { error: tr("mongo.decimal128HasMost34Significant") };
      }
      return { value: { t: "obj", entries: [["$numberDecimal", { t: "str", v: t.replace(/^\+/, "") }]] } };
    }
    case "bool":
      if (/^(true|1)$/i.test(t)) return { value: { t: "bool", v: true } };
      if (/^(false|0)$/i.test(t)) return { value: { t: "bool", v: false } };
      return { error: tr("mongo.booleanMustTrueFalse") };
    case "date": {
      const iso = dateIso(t);
      return iso ? { value: { t: "obj", entries: [["$date", { t: "str", v: iso }]] } } : { error: tr("mongo.dateFormat") };
    }
    case "objectId":
      return /^[0-9a-fA-F]{24}$/.test(t)
        ? { value: { t: "obj", entries: [["$oid", { t: "str", v: t.toLowerCase() }]] } }
        : { error: tr("mongo.objectIdMust24HexDigits") };
    case "null":
      return { value: { t: "null" } };
    default:
      return { error: tr("mongo.editTypeJSONEditor") };
  }
}

/** `2024-05-01`, `2024-05-01 08:30[:00[.123]]`, with `Z` / `+08:00` or without (UTC) → ISO text. */
export function dateIso(text: string): string | null {
  const m = /^(\d{4})-(\d{2})-(\d{2})(?:[T ](\d{2}):(\d{2})(?::(\d{2})(\.\d{1,9})?)?)?\s*(Z|[+-]\d{2}:?\d{2})?$/i.exec(text.trim());
  if (!m) return null;
  const [, y, mo, d, h = "00", mi = "00", s = "00", frac = "", zone = "Z"] = m;
  const ms = frac ? frac.slice(1, 4).padEnd(3, "0") : "000";
  const z = zone.toUpperCase() === "Z" ? "Z" : zone.length === 5 ? `${zone.slice(0, 3)}:${zone.slice(3)}` : zone;
  const t = Date.parse(`${y}-${mo}-${d}T${h}:${mi}:${s}.${ms}${z}`);
  if (Number.isNaN(t)) return null;
  // Date.parse rolls 2024-02-31 over to March: refuse that.
  const back = new Date(Date.parse(`${y}-${mo}-${d}T00:00:00Z`));
  if (back.getUTCDate() !== Number(d) || back.getUTCMonth() + 1 !== Number(mo)) return null;
  // Whole seconds without `.000`, like the server's relaxed Extended JSON.
  return new Date(t).toISOString().replace(".000Z", "Z");
}
