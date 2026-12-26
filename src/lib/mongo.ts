// MongoDB shell text in the editor: splitting into statements and completion.
//
// A statement ends at a top-level `;`, or at a line break outside brackets when the next
// line does not continue it (a chained `.sort(…)` on the next line belongs to the same
// statement).
import type { Completion, CompletionContext, CompletionResult } from "@codemirror/autocomplete";

import type { Statement } from "./sql";
import { tr } from "@/i18n";

function skipString(src: string, i: number): number {
  const q = src[i];
  let j = i + 1;
  while (j < src.length && src[j] !== q) {
    if (src[j] === "\\") j++;
    else if (src[j] === "\n" && q !== "`") return j;
    j++;
  }
  return Math.min(src.length, j + 1);
}

/** `/` starts a regex literal when it follows something that cannot end an expression. */
function regexAllowed(src: string, i: number): boolean {
  let j = i - 1;
  while (j >= 0 && (src[j] === " " || src[j] === "\t" || src[j] === "\n" || src[j] === "\r")) j--;
  return j < 0 || "(,:[{=!&|?;".includes(src[j]);
}

function skipRegex(src: string, i: number): number {
  let j = i + 1;
  let cls = false;
  while (j < src.length && src[j] !== "\n") {
    const c = src[j];
    if (c === "\\") j++;
    else if (c === "[") cls = true;
    else if (c === "]") cls = false;
    else if (c === "/" && !cls) {
      j++;
      while (j < src.length && /[a-z]/i.test(src[j])) j++;
      return j;
    }
    j++;
  }
  return j;
}

/** Index of the next character that is not whitespace or a comment, from `i`. */
function nextCode(src: string, i: number): number {
  for (;;) {
    while (i < src.length && /\s/.test(src[i])) i++;
    if (src.startsWith("//", i)) {
      const nl = src.indexOf("\n", i);
      i = nl === -1 ? src.length : nl;
    } else if (src.startsWith("/*", i)) {
      const end = src.indexOf("*/", i + 2);
      i = end === -1 ? src.length : end + 2;
    } else {
      return i;
    }
  }
}

export function splitMongo(src: string): Statement[] {
  const out: Statement[] = [];
  const n = src.length;
  let start = 0;
  let depth = 0;
  let i = 0;
  const push = (endText: number, endAll: number) => {
    const raw = src.slice(start, endText);
    if (!isBlankMongo(raw)) {
      const lead = raw.length - raw.trimStart().length;
      const text = raw.trim();
      out.push({ text, from: start + lead, to: start + lead + text.length, end: endAll });
    }
    start = endAll;
  };
  while (i < n) {
    const c = src[i];
    if (c === "/" && src[i + 1] === "/") {
      const nl = src.indexOf("\n", i);
      i = nl === -1 ? n : nl;
    } else if (c === "/" && src[i + 1] === "*") {
      const end = src.indexOf("*/", i + 2);
      i = end === -1 ? n : end + 2;
    } else if (c === '"' || c === "'" || c === "`") {
      i = skipString(src, i);
    } else if (c === "/" && regexAllowed(src, i)) {
      i = skipRegex(src, i);
    } else if (c === "(" || c === "[" || c === "{") {
      depth++;
      i++;
    } else if (c === ")" || c === "]" || c === "}") {
      depth = Math.max(0, depth - 1);
      i++;
    } else if (c === ";" && depth === 0) {
      push(i, i + 1);
      i++;
    } else if (c === "\n" && depth === 0) {
      const next = nextCode(src, i);
      const current = src.slice(start, i);
      // Continues on the next line: a chained call, or an operator left dangling.
      const continues = src[next] === "." || /[.,(=+\-*&|?:]\s*$/.test(current.replace(/\/\/[^\n]*$/, ""));
      if (!continues && !isBlankMongo(current)) push(i, i);
      i++;
    } else {
      i++;
    }
  }
  push(n, n);
  return out;
}

export function isBlankMongo(s: string): boolean {
  return s.replace(/\/\/[^\n]*|\/\*[\s\S]*?(\*\/|$)/g, "").trim() === "";
}

/** The statement under the cursor (same rules as SQL: same line first, then next, then previous). */
export function mongoStatementAt(src: string, pos: number): Statement | null {
  const all = splitMongo(src);
  if (all.length === 0) return null;
  for (const s of all) if (pos >= s.from && pos <= Math.max(s.to, s.end)) return s;
  let before: Statement | null = null;
  let after: Statement | null = null;
  for (const s of all) {
    if (s.to <= pos) before = s;
    else if (!after && s.from >= pos) after = s;
  }
  if (before && !src.slice(before.to, pos).includes("\n")) return before;
  return after ?? before;
}

// ---- Completion ----------------------------------------------------------------------

const opt = (label: string, detail: string, type = "function", apply?: string): Completion => ({
  label,
  detail,
  type,
  apply,
});

const COLLECTION_METHODS = (): Completion[] => [
  opt("find", tr("mongo.find"), "method", "find({})"),
  opt("findOne", tr("mongo.findOne"), "method", "findOne({})"),
  opt("aggregate", tr("mongo.aggregate"), "method", "aggregate([])"),
  opt("countDocuments", tr("mongo.exactCount"), "method", "countDocuments({})"),
  opt("estimatedDocumentCount", tr("mongo.estimatedCount"), "method", "estimatedDocumentCount()"),
  opt("distinct", tr("mongo.distinctValues"), "method", 'distinct("")'),
  opt("insertOne", tr("mongo.insertOne"), "method", "insertOne({})"),
  opt("insertMany", tr("mongo.insertMany"), "method", "insertMany([])"),
  opt("updateOne", tr("mongo.updateOne"), "method", "updateOne({}, { $set: {} })"),
  opt("updateMany", tr("mongo.updateMany"), "method", "updateMany({}, { $set: {} })"),
  opt("replaceOne", tr("mongo.replaceOne"), "method", "replaceOne({}, {})"),
  opt("deleteOne", tr("mongo.deleteOne"), "method", "deleteOne({})"),
  opt("deleteMany", tr("mongo.deleteMany"), "method", "deleteMany({})"),
  opt("getIndexes", tr("mongo.listIndexes"), "method", "getIndexes()"),
  opt("createIndex", tr("mongo.createIndex"), "method", "createIndex({})"),
  opt("drop", tr("mongo.dropCollection"), "method", "drop()"),
];

const CURSOR_METHODS = (): Completion[] => [
  opt("sort", tr("explain.sort"), "method", "sort({})"),
  opt("limit", tr("mongo.limit"), "method", "limit(20)"),
  opt("skip", tr("conn.skip"), "method", "skip(0)"),
  opt("projection", tr("mongo.projection"), "method", "projection({})"),
  opt("count", tr("mongo.count"), "method", "count()"),
  opt("explain", tr("tabs.explain"), "method", "explain()"),
  opt("hint", tr("mongo.useIndex"), "method", "hint({})"),
  opt("maxTimeMS", tr("mongo.timeout"), "method", "maxTimeMS(5000)"),
  opt("collation", tr("design.collation"), "method", 'collation({ locale: "zh" })'),
  opt("toArray", "", "method", "toArray()"),
];

const DB_METHODS = (): Completion[] => [
  opt("getCollection", tr("mongo.getCollectionName"), "method", 'getCollection("")'),
  opt("getCollectionNames", tr("mongo.collectionNames"), "method", "getCollectionNames()"),
  opt("getSiblingDB", tr("mongo.anotherDatabase"), "method", 'getSiblingDB("")'),
  opt("runCommand", tr("mongo.runCommand"), "method", "runCommand({})"),
  opt("adminCommand", tr("mongo.runAdminCommand"), "method", "adminCommand({})"),
  opt("stats", tr("mongo.databaseStats"), "method", "stats()"),
  opt("createCollection", tr("mongo.createCollection"), "method", 'createCollection("")'),
  opt("dropDatabase", tr("mongo.dropDatabase"), "method", "dropDatabase()"),
];

const TOP_LEVEL = (): Completion[] => [
  opt("db", tr("mongo.currentDatabase"), "variable"),
  opt("use", tr("mongo.switchDatabase"), "keyword", "use "),
  opt("show dbs", tr("mongo.listDatabases"), "keyword"),
  opt("show collections", tr("mongo.listCollections"), "keyword"),
  opt("ObjectId", "ObjectId", "function", 'ObjectId("")'),
  opt("ISODate", tr("transfer.date"), "function", 'ISODate("")'),
  opt("NumberLong", "Int64", "function", "NumberLong()"),
  opt("NumberInt", "Int32", "function", "NumberInt()"),
  opt("NumberDecimal", "Decimal128", "function", 'NumberDecimal("")'),
  opt("UUID", "UUID", "function", 'UUID("")'),
  opt("Timestamp", "Timestamp", "function", "Timestamp({ t: 0, i: 0 })"),
];

const OPERATORS = (): [string, string][] => [
  // Query
  ["$eq", tr("mongo.equal")],
  ["$ne", tr("mongo.notEqual")],
  ["$gt", tr("mongo.greaterThan")],
  ["$gte", tr("mongo.greaterThanEqual")],
  ["$lt", tr("mongo.lessThan")],
  ["$lte", tr("mongo.lessThanEqual")],
  ["$in", tr("mongo.list")],
  ["$nin", tr("mongo.notList")],
  ["$and", tr("mongo.and")],
  ["$or", tr("mongo.or")],
  ["$nor", tr("mongo.nor")],
  ["$not", tr("mongo.not")],
  ["$exists", tr("mongo.fieldExists")],
  ["$type", tr("mongo.bsonType")],
  ["$regex", tr("mongo.regex")],
  ["$options", tr("mongo.regexOptions")],
  ["$expr", tr("design.expression")],
  ["$elemMatch", tr("mongo.arrayElementMatch")],
  ["$size", tr("mongo.arrayLength")],
  ["$all", tr("mongo.containsAll")],
  ["$text", tr("mongo.textSearch")],
  ["$search", tr("mongo.searchTerms")],
  // Update
  ["$set", tr("mongo.setFields")],
  ["$unset", tr("mongo.removeFieldsTitle")],
  ["$inc", tr("mongo.increment")],
  ["$mul", tr("mongo.multiply")],
  ["$min", tr("mongo.takeSmaller")],
  ["$max", tr("mongo.takeLarger")],
  ["$rename", tr("mongo.renameField")],
  ["$push", tr("mongo.pushArray")],
  ["$addToSet", tr("mongo.addSet")],
  ["$pull", tr("mongo.pullArray")],
  ["$pop", tr("mongo.popFirstLast")],
  ["$currentDate", tr("mongo.currentDate")],
  ["$setOnInsert", tr("mongo.setInsert")],
  ["$each", tr("mongo.multipleValues")],
  // Aggregation stages
  ["$match", tr("mongo.filter")],
  ["$group", tr("mongo.group")],
  ["$project", tr("mongo.project")],
  ["$addFields", tr("mongo.addFields")],
  ["$sort", tr("explain.sort")],
  ["$limit", tr("mongo.limitLabel")],
  ["$skip", tr("conn.skip")],
  ["$unwind", tr("mongo.unwindArray")],
  ["$lookup", tr("mongo.lookup")],
  ["$count", tr("mongo.count")],
  ["$facet", tr("mongo.facet")],
  ["$bucket", tr("mongo.bucket")],
  ["$sample", tr("mongo.randomSample")],
  ["$replaceRoot", tr("mongo.replaceRoot")],
  ["$out", tr("mongo.writeCollection")],
  ["$merge", tr("mongo.mergeIntoCollection")],
  // Accumulators / expressions
  ["$sum", tr("mongo.sum")],
  ["$avg", tr("mongo.average")],
  ["$first", tr("mongo.first")],
  ["$last", tr("mongo.last")],
  ["$concat", tr("mongo.concatenateStrings")],
  ["$dateToString", tr("mongo.dateString")],
  ["$toString", tr("mongo.string")],
  ["$ifNull", tr("mongo.replaceNulls")],
  ["$cond", tr("mongo.condition")],
];

const OPERATOR_OPTIONS = (): Completion[] => OPERATORS().map(([label, detail]) => ({ label, detail, type: "keyword" }));

/** Names usable after `db.` without quoting. */
const SIMPLE_NAME = /^[A-Za-z_$][A-Za-z0-9_$.]*$/;

/**
 * Completion for the Mongo editor. `collections()` returns the collection names of the
 * tab's current database (may be empty while they load).
 */
export function mongoCompletion(collections: () => string[]) {
  return (ctx: CompletionContext): CompletionResult | null => {
    const line = ctx.state.doc.lineAt(ctx.pos);
    const before = line.text.slice(0, ctx.pos - line.from);

    // `$` operators inside objects.
    const op = /\$[A-Za-z]*$/.exec(before);
    if (op) {
      return { from: ctx.pos - op[0].length, options: OPERATOR_OPTIONS(), validFor: /^\$[A-Za-z]*$/ };
    }

    // `db.coll.<method>`
    const coll = /\bdb\.(?:[A-Za-z_$][\w$]*|getCollection\(\s*["'][^"']*["']\s*\))\.([A-Za-z]*)$/.exec(before);
    if (coll && !/^db\.(getSiblingDB)/.test(coll[0])) {
      return { from: ctx.pos - coll[1].length, options: COLLECTION_METHODS(), validFor: /^[A-Za-z]*$/ };
    }

    // `db.<collection or method>`
    const dbDot = /\bdb\.([A-Za-z_$][\w$]*)?$/.exec(before);
    if (dbDot) {
      const names = collections().map(
        (name): Completion =>
          SIMPLE_NAME.test(name) && !name.includes(".")
            ? { label: name, type: "class", detail: tr("explain.collection"), boost: 1 }
            : { label: name, type: "class", detail: tr("explain.collection"), apply: `getCollection(${JSON.stringify(name)})`, boost: 1 },
      );
      return {
        from: ctx.pos - (dbDot[1]?.length ?? 0),
        options: [...names, ...DB_METHODS()],
        validFor: /^[\w$]*$/,
      };
    }

    // `).<cursor method>`
    const chain = /\)\s*\.([A-Za-z]*)$/.exec(before);
    if (chain) {
      return { from: ctx.pos - chain[1].length, options: CURSOR_METHODS(), validFor: /^[A-Za-z]*$/ };
    }
    if (/^\s*\.([A-Za-z]*)$/.test(before)) {
      const m = /\.([A-Za-z]*)$/.exec(before)!;
      return { from: ctx.pos - m[1].length, options: CURSOR_METHODS(), validFor: /^[A-Za-z]*$/ };
    }

    // `use <database>` is completed by the toolbar; top-level words otherwise.
    const word = ctx.matchBefore(/[A-Za-z]+$/);
    if (!word || (word.from === word.to && !ctx.explicit)) return null;
    // Only at the start of a statement or inside call arguments.
    return { from: word.from, options: TOP_LEVEL(), validFor: /^[A-Za-z ]*$/ };
  };
}
