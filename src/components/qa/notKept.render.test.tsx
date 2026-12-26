// 1.17.0: a question the history didn't keep (it held a password, `NOT_KEPT`) can't be asked
// again, so its card shows no button that would ask it again: not Retry, not Ask Again, and its
// understanding can't be changed to ask again with the changes. A kept query can still be run
// again. Other cards keep all of them.
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { tr } from "@/i18n";
import { NOT_KEPT } from "@/lib/notKept";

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

const info = { conn: { aiSeesResults: false, overviewSamples: false }, autoRun: true, production: false, kind: "postgres", source: "openAi", sourceError: null, send: "schema", claudeFound: true };
const base = {
  id: "c1", at: 1765000000000, question: "这周新注册了多少用户😀", database: "v117", parent: null, parentQuestion: null, corrected: false, requestId: null, asked: null,
  assumptions: [{ text: "这周从周一算起" }], sql: "", editedSql: false, summary: "", emptySummary: "", run: null, outcome: "pending", error: null, estimate: null, aiMs: null,
  fromHistory: true, view: { show: false, spec: null },
};

function render(patch: object): { buttons: string[]; text: string; html: string } {
  const html = renderToStaticMarkup(
    <CardView card={{ ...base, ...patch } as never} info={info as never} kind="postgres" isLast onRun={() => {}} onForce={() => {}} onCancel={() => {}} onFollowUp={() => {}} onOpenInQuery={() => {}} onView={() => {}} onEditSql={() => {}} onReask={() => {}} onRetry={() => {}} onNarrow={() => {}} />,
  );
  const buttons = [...html.matchAll(/<button[^>]*>([\s\S]*?)<\/button>/g)].map((m) => m[1].replace(/<[^>]+>/g, "").trim());
  return { buttons, text: html.replace(/<[^>]+>/g, ""), html };
}

const lost = { question: NOT_KEPT };
const aiError = { phase: "done", outcome: "error", error: "Connection refused", errorCode: "AI_UNREACHABLE" };
const stopped = { phase: "done", outcome: "cancelled" };
const answered = { phase: "done", outcome: "ok" };

describe("a question not kept can't be asked again", () => {
  it("the AI gave nothing usable: no Retry (AI Settings stays)", () => {
    expect(render(aiError).buttons).toContain(tr("qa.retry"));
    const r = render({ ...aiError, ...lost });
    expect(r.buttons).not.toContain(tr("qa.retry"));
    expect(r.buttons).toContain(tr("qa.aiSettings"));
    expect(r.text).toContain(tr("common.notKept"));
  });

  it("stopped before there was a query: no Ask Again; with a query, Run Again stays", () => {
    expect(render(stopped).buttons).toContain(tr("qa.askAgain"));
    const r = render({ ...stopped, ...lost });
    expect(r.buttons).not.toContain(tr("qa.askAgain"));
    expect(r.text).toContain(tr("qa.cancelled"));
    expect(render({ ...stopped, ...lost, sql: "select count(*) from users" }).buttons).toContain(tr("qa.runAgain"));
  });

  it("its understanding is shown, not editable, so it can't be asked again with changes", () => {
    const kept = render(answered);
    expect(kept.text).toContain("这周从周一算起");
    expect(kept.html).toContain(`title="${tr("qa.editItem")}"`);
    const r = render({ ...answered, ...lost });
    expect(r.text).toContain("这周从周一算起");
    expect(r.html).not.toContain(`title="${tr("qa.editItem")}"`);
    expect(r.html).not.toContain("cursor-text");
    expect(r.buttons).not.toContain(tr("qa.reask"));
  });
});
