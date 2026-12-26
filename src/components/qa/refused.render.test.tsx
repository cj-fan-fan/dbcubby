// 1.18.0 walkthrough: Ask on a database it isn't for (MariaDB for now, Redis) stops before anything
// goes to the AI or the database. The card shows the backend's sentence as it is, not after
// 「查询出错了」 / "The query failed", which would say a query ran. Other errors keep it.
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, describe, expect, it, vi } from "vitest";

import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict, tr } from "@/i18n";

// The data grid draws on a canvas in the browser; none of these cards has a result.
vi.mock("@glideapps/glide-data-grid", async (original) => {
  const glide = await original<typeof import("@glideapps/glide-data-grid")>();
  return { ...glide, DataEditor: () => <div role="grid" /> };
});
vi.mock("@/components/grid/ResultGrid", async (original) => {
  const grid = await original<typeof import("@/components/grid/ResultGrid")>();
  return { ...grid, ResultGrid: () => <div role="grid" /> };
});

const { CardView } = await import("./QaTabView");

const info = { conn: { aiSeesResults: false, overviewSamples: false }, autoRun: true, production: false, kind: "mysql", source: "openAi", sourceError: null, send: "schema", claudeFound: true };
const base = {
  id: "c1", at: 1765000000000, question: "这周新增了多少用户？", database: "shop", parent: null, parentQuestion: null, corrected: false, requestId: null, asked: null,
  assumptions: [], sql: "", editedSql: false, summary: "", emptySummary: "", run: null, estimate: null, aiMs: null,
  fromHistory: false, view: { show: false, spec: null }, phase: "done", outcome: "error",
};

/** The backend's sentences (src-tauri/src/i18n/msg/qa.rs). */
const SAID = {
  zh: {
    QA_MARIADB: "AI 工具已经可以读 MariaDB，问答要等以后的版本。问题没有发给 AI，查询标签页照常能用",
    QA_REDIS: "Redis 存的是键值，没有表和列，问答不支持 Redis",
  },
  en: {
    QA_MARIADB: "AI tools can already read MariaDB; Ask will come in a later version. The question wasn’t sent to the AI, and query tabs work as usual",
    QA_REDIS: "Redis stores keys and values with no tables or columns, so Ask doesn’t support it",
  },
};

function text(error: string, errorCode: string): string {
  const html = renderToStaticMarkup(
    <CardView card={{ ...base, error, errorCode } as never} info={info as never} kind="mysql" isLast onRun={() => {}} onForce={() => {}} onCancel={() => {}} onFollowUp={() => {}} onOpenInQuery={() => {}} onView={() => {}} onEditSql={() => {}} onReask={() => {}} onRetry={() => {}} onNarrow={() => {}} />,
  );
  return html.replace(/<!-- -->/g, "").replace(/<[^>]+>/g, "|");
}

describe.each(["zh", "en"] as const)("Ask refused for the database, %s", (lang) => {
  afterAll(() => setDict("zh", zh));

  it("says only why", () => {
    setDict(lang, { zh, en }[lang]);
    const failed = tr("qa.errorHelp", { error: "" });
    for (const [code, said] of Object.entries(SAID[lang])) {
      const t = text(said, code);
      expect(t).toContain(`|${said}|`);
      expect(t).not.toContain(failed);
    }
    // A database's own error still says the query failed.
    expect(text("Table shop.users does not exist", "1146 (42S02)")).toContain(`|${failed}Table shop.users does not exist|`);
  });
});
