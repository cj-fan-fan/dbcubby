// When "let the AI see results" is on and more than the marked columns are kept from the AI
// (a view whose definition this login can't see, a check that couldn't finish), the card says
// why under the line naming the hidden columns, in the UI language as the backend gave it.
// An older backend that gives no reasons still shows the hidden columns.
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { tr } from "@/i18n";

// The data grid draws on a canvas in the browser.
vi.mock("@glideapps/glide-data-grid", async (original) => {
  const glide = await original<typeof import("@glideapps/glide-data-grid")>();
  return { ...glide, DataEditor: () => <div role="grid" /> };
});
vi.mock("@/components/grid/ResultGrid", async (original) => {
  const grid = await original<typeof import("@/components/grid/ResultGrid")>();
  return { ...grid, ResultGrid: () => <div role="grid" /> };
});

const { CardView } = await import("./QaTabView");

const info = (sees: boolean, production = false) => ({
  conn: { aiSeesResults: sees, overviewSamples: false },
  autoRun: true,
  production,
  kind: "mysql",
  source: "openAi",
  sourceError: null,
  send: "schema",
  claudeFound: true,
});
const why = "视图 `shop`.`v_city` 的定义这个登录看不到，列 bio 不发给 AI。要发，可以运行：GRANT SHOW VIEW ON `shop`.`v_city` TO 'reader'@'%'";
const run = (patch: object) => ({
  runId: "r1",
  columns: [
    { name: "city", typeName: "VARCHAR", kind: "text" },
    { name: "bio", typeName: "TEXT", kind: "text" },
  ],
  rows: [["Hobart", "x"]],
  aiHidden: [false, true],
  truncated: false,
  elapsedMs: 3,
  estimate: null,
  maxRows: 1000,
  bytesCapped: false,
  cellsCut: 0,
  ...patch,
});
const card = (r: object) => ({
  id: "c1", at: 1765000000000, question: "各城市的用户", database: "shop", parent: null, parentQuestion: null, corrected: false, requestId: null, asked: null,
  assumptions: [], sql: "SELECT city, bio FROM v_city", editedSql: false, summary: "", emptySummary: "", run: r, outcome: "ok", phase: "done", error: null, estimate: null, aiMs: null,
  fromHistory: false, view: { show: false, spec: null },
});

function text(r: object, i: object): string {
  const html = renderToStaticMarkup(
    <CardView card={card(r) as never} info={i as never} kind="mysql" isLast onRun={() => {}} onForce={() => {}} onCancel={() => {}} onFollowUp={() => {}} onOpenInQuery={() => {}} onView={() => {}} onEditSql={() => {}} onReask={() => {}} onRetry={() => {}} onNarrow={() => {}} />,
  );
  return html.replace(/<[^>]+>/g, "").replace(/&#x27;/g, "'").replace(/&quot;/g, '"').replace(/&amp;/g, "&");
}

describe("why columns don't go to the AI", () => {
  it("each reason is shown under the hidden columns", () => {
    const t = text(run({ aiHiddenWhy: [why, "第二条原因"] }), info(true));
    expect(t).toContain(tr("qa.hiddenColumns", { columns: "bio" }));
    expect(t).toContain(why);
    expect(t).toContain("第二条原因");
  });

  it("reasons from the checks and a made sensitive name show together, each once", () => {
    const made = tr("qa.madeNameHidden");
    const count = (t: string, part: string) => t.split(part).length - 1;
    const both = run({ aiHidden: [true, true], aiHiddenWhy: [why, made], allHidden: "madeName" });
    const t = text(both, info(true));
    // One line names the columns, then one line per reason: none repeated.
    expect(count(t, tr("qa.hiddenColumns", { columns: "city, bio" }))).toBe(1);
    expect(count(t, why)).toBe(1);
    expect(count(t, made)).toBe(1);
    expect(t.indexOf(tr("qa.hiddenColumns", { columns: "city, bio" }))).toBeLessThan(t.indexOf(why));
    expect(t.indexOf(why)).toBeLessThan(t.indexOf(made));
    // Saying the owner still sees the rows is left to the line naming the columns.
    expect(made).not.toMatch(/照常能看到|still see/);
    for (const i of [info(false), info(true, true)]) {
      const off = text(both, i);
      expect(off).not.toContain(why);
      expect(off).not.toContain(made);
    }
  });

  it("an older backend without reasons still names the hidden columns", () => {
    const t = text(run({}), info(true));
    expect(t).toContain(tr("qa.hiddenColumns", { columns: "bio" }));
    expect(t).not.toContain(why);
  });

  it("nothing about the AI when results aren't sent to it", () => {
    for (const i of [info(false), info(true, true)]) {
      const t = text(run({ aiHiddenWhy: [why] }), i);
      expect(t).not.toContain(tr("qa.hiddenColumns", { columns: "bio" }));
      expect(t).not.toContain(why);
    }
  });
});
