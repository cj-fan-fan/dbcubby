// Ask on MongoDB 8 with fields marked: text made of whole objects shows as [已隐藏]. The owner is
// told why under the table, and that column is marked as not sent to the AI. A query that makes a
// field named like a sensitive one sends nothing of its result to the AI; the owner is told why.
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, describe, expect, it, vi } from "vitest";

import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict, tr } from "@/i18n";

// The grid draws on a canvas in the browser: here it gives its column names.
vi.mock("@glideapps/glide-data-grid", async (original) => {
  const glide = await original<typeof import("@glideapps/glide-data-grid")>();
  return { ...glide, DataEditor: () => <div role="grid" /> };
});
vi.mock("@/components/grid/ResultGrid", async (original) => {
  const grid = await original<typeof import("@/components/grid/ResultGrid")>();
  return { ...grid, ResultGrid: ({ result }: { result: { columns: { name: string }[] } }) => <div role="grid">{result.columns.map((c) => c.name).join(";")}</div> };
});

const { CardView } = await import("./QaTabView");

const info = { conn: { aiSeesResults: true, overviewSamples: false }, autoRun: true, production: false, kind: "mongodb", source: "openAi", sourceError: null, send: "schema", claudeFound: true };
const base = {
  id: "c1", at: 1765000000000, question: "q", database: "shop", parent: null, parentQuestion: null, corrected: false, requestId: null, asked: null,
  assumptions: [], sql: "db.users.aggregate([])", editedSql: false, summary: "", emptySummary: "", estimate: null, aiMs: null,
  fromHistory: false, view: { show: false, spec: null }, phase: "done", outcome: "ok",
};
const run = {
  runId: "r1",
  columns: [{ name: "name", typeName: "", kind: "text" }, { name: "label", typeName: "", kind: "text" }],
  rows: [["ann", "[已隐藏]"], ["bob", "7"]],
  aiHidden: [false, true],
  truncated: false, elapsedMs: 1, estimate: null, maxRows: 1000, bytesCapped: false, cellsCut: 0,
};

function text(patch: object, conn: object = info.conn): string {
  const html = renderToStaticMarkup(
    <CardView card={{ ...base, run: { ...run, ...patch } } as never} info={{ ...info, conn } as never} kind="mongodb" isLast onRun={() => {}} onForce={() => {}} onCancel={() => {}} onFollowUp={() => {}} onOpenInQuery={() => {}} onView={() => {}} onEditSql={() => {}} onReask={() => {}} onRetry={() => {}} onNarrow={() => {}} />,
  );
  return html.replace(/<!-- -->/g, "").replace(/<[^>]+>/g, "|");
}

describe.each(["zh", "en"] as const)("Ask: text made of objects, names made by the query, %s", (lang) => {
  afterAll(() => setDict("zh", zh));

  it("says why a column shows [已隐藏] and marks it", () => {
    setDict(lang, { zh, en }[lang]);
    const note = tr("qa.objectsAsText");
    expect(note).toContain(lang === "zh" ? "[已隐藏]" : "[hidden]");
    const t = text({ objectsAsText: [false, true] });
    expect(t).toContain(`|${note}|`);
    expect(t).toContain("name;label ⦸");
    expect(t).toContain(tr("qa.hiddenColumns", { columns: "label" }));
    // Without such a column: no note.
    expect(text({})).not.toContain(note);
    expect(text({ objectsAsText: [false, false] })).not.toContain(note);
  });

  it("says why nothing goes to the AI when the query makes a sensitive name", () => {
    setDict(lang, { zh, en }[lang]);
    const why = tr("qa.madeNameHidden");
    const t = text({ aiHidden: [true, true], allHidden: "madeName", rows: [["ann", "true"]] });
    expect(t).toContain(`|${why}|`);
    expect(t).toContain("name ⦸;label ⦸");
    // When nothing goes to the AI anyway (the setting is off), not said.
    expect(text({ aiHidden: [true, true], allHidden: "madeName" }, { ...info.conn, aiSeesResults: false })).not.toContain(why);
    expect(text({ aiHidden: [true, true] })).not.toContain(why);
  });
});
