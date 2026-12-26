// @vitest-environment node
// A finished Redis import or test data run whose keys didn't all go in: the headline counts the
// keys skipped because they were there, those not written, those maybe written in part and
// those gone (deleted to be overwritten, not written again) each apart (up to 2.0.0 the ones not
// written were counted as skipped, under a green check), "key" or "keys" by the count, and the
// card isn't green. Without anything gone wrong the card is as it was.
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";

import type { BackupName } from "@/lib/backup";
import type { Progress, Summary } from "@/lib/transfer";
import type { JobEntry } from "@/stores/transfers";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict, tr } from "@/i18n";

vi.mock("zustand", async (original) => {
  const zustand = await original<typeof import("zustand")>();
  const { createStore } = await import("zustand/vanilla");
  const { useSyncExternalStore } = await import("react");
  type Init = import("zustand").StateCreator<unknown>;
  const make = (init: Init) => {
    const api = createStore<unknown>()(init);
    const use = (select = (s: unknown) => s) =>
      useSyncExternalStore(api.subscribe, () => select(api.getState()), () => select(api.getState()));
    return Object.assign(use, api);
  };
  return { ...zustand, create: (init?: Init) => (init ? make(init) : make) };
});

async function render(job: Partial<JobEntry>): Promise<string> {
  const { useTransfers } = await import("@/stores/transfers");
  const { TransferPanel } = await import("./TransferPanel");
  useTransfers.setState({
    jobs: [{ id: "j", kind: "import", title: "t", connName: "c", path: "", startedAt: 0, progress: null, done: null, startError: null, cancelling: false, ...job }],
  });
  return renderToStaticMarkup(<TransferPanel />);
}

const done = (summary: Summary, kind: JobEntry["kind"] = "import") =>
  render({ kind, keys: true, done: { jobId: "j", ok: true, cancelled: false, summary, error: null } });
const running = (progress: Partial<Progress>, kind: JobEntry["kind"]) =>
  render({ kind, keys: true, startedAt: Date.now(), progress: { jobId: "j", stage: "s", rows: 5, totalRows: 10, bytes: 0, totalBytes: null, errors: 0, itemsDone: 0, itemsTotal: 0, ...progress } });
/** The text, tags dropped. */
const text = (html: string) => html.replace(/<[^>]+>/g, "");
const green = (html: string) => html.includes("bg-success/12 text-success") && html.includes("lucide-circle-check");
const yellow = (html: string) => html.includes("bg-warning/12 text-warning") && html.includes("lucide-triangle-alert") && !html.includes("bg-success");

afterAll(() => setDict("zh", zh));
afterEach(() => vi.useRealTimers());
// A backup is named by its time to the second, "today" here.
const today = () => vi.useFakeTimers({ now: new Date(2026, 5, 1, 12, 30), toFake: ["Date"] });

describe("a Redis key job with keys that didn't go in", () => {
  it.each([
    ["zh", "导入了 34 个 key，跳过 2 个，用时不到 1 秒，134 个没有导入"],
    ["en", "Imported 34 keys, skipped 2 in under 1 s, 134 not imported"],
  ] as const)("%s: skipped and not imported are counted apart, and the card isn't green", async (lang, headline) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const html = await done({ rows: 34, skipped: 2, failed: 134, elapsedMs: 10, files: [], notes: [] });
    expect(text(html)).toContain(headline);
    expect(yellow(html)).toBe(true);
  });

  // English puts the time first: "No keys were imported in under 1 s" read as "none in under a
  // second" (up to 2.0.0). Chinese as before.
  it.each([
    ["zh", "没有一个 key 生成成功，用时不到 1 秒，200 个没有生成", "没有一个 key 导入成功，用时不到 1 秒，1 个没有导入", "没有一个 key 导入成功，跳过 1 个，用时 2.5 秒，1 个没有导入"],
    ["en", "Finished in under 1 s: no keys were generated, 200 not generated", "Finished in under 1 s: no keys were imported, 1 not imported", "Finished in 2.5 s: no keys were imported, skipped 1, 1 not imported"],
  ] as const)("%s: none written doesn't read as done", async (lang, generated, imported, skipped) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const html = await done({ rows: 0, skipped: 0, failed: 200, elapsedMs: 10, files: [], notes: [] }, "datagen");
    expect(text(html)).toContain(generated);
    expect(yellow(html)).toBe(true);
    expect(text(await done({ rows: 0, skipped: 0, failed: 1, elapsedMs: 10, files: [], notes: [] }))).toContain(imported);
    expect(text(await done({ rows: 0, skipped: 1, failed: 1, elapsedMs: 2500, files: [], notes: [] }))).toContain(skipped);
  });

  const before: BackupName = { createdMs: new Date(2026, 5, 1, 12, 1, 5).getTime(), kind: "redis", source: { type: "beforeChange", op: "import", targets: [], statement: null, client: null }, tables: [{ name: "db11" }] };
  it.each([
    ["zh", "没有了的 key，原来的值在导入之前自动做的那份备份里（备份列表里 {time} 的“导入覆盖 db11 之前”）。先解决上面说的原因"],
    ["en", "For the keys that are gone, the old values are in the backup made automatically before the import (“Before importing into db11”, {time}, in the backup list). First fix the cause above"],
  ] as const)("%s: keys an import left gone: after the notes, which backup has their old values, named as the list names it", async (lang, said) => {
    today();
    setDict(lang, lang === "zh" ? zh : (en as never));
    const sentence = said.replace("{time}", "12:01:05");
    const summary = { rows: 0, skipped: 0, failed: 1, lost: 2, elapsedMs: 10, files: [], notes: ["gone: a, b", "not imported: c"] };
    const t = text(await done({ ...summary, before }));
    expect(t).toContain(sentence);
    expect(t.indexOf(sentence)).toBeGreaterThan(t.indexOf("not imported: c"));
    // No such backup (backups off, chose not to back up, or went on without it): not said.
    expect(text(await done(summary))).not.toContain(sentence.slice(0, 12));
    // Nothing gone: not said.
    expect(text(await done({ ...summary, lost: 0, before }))).not.toContain(sentence.slice(0, 12));
  });

  const failed = (data: Record<string, unknown> | undefined, kind: JobEntry["kind"] = "import") =>
    render({ kind, keys: true, done: { jobId: "j", ok: false, cancelled: false, summary: null, error: { kind: "connection", message: "Connection reset by peer (os error 54)", data } } }).then(text);
  it.each([
    ["zh", "连接断开（或者服务器没有响应）时，正在写的那一批 key 里，有的可能已经改了，有的可能已经删掉、新的还没写进去。", "原来的值在导入之前自动做的那份备份里（备份列表里 {time} 的“导入覆盖 db11 之前”）：", "生成测试数据之前没有备份这些 key。", "连接断开（或者服务器没有响应）时，正在写的那一批 key 里，有的可能已经写进去了，有的可能只写了一部分。", "再导入一次时选“跳过”，只写了一部分的 key 会被当成已经导入过，不会补上；", "再生成一次时不选“覆盖”的话，只写了一部分的 key 会被当成已经存在而跳过，不会补上；"],
    ["en", "In the batch of keys being written when the connection dropped (or the server stopped answering), some may have been changed already, and some may have been deleted without the new value written yet.", "The old values are in the backup made automatically before the import (“Before importing into db11”, {time}, in the backup list):", "These keys weren’t backed up before the test data was generated.", "In the batch of keys being written when the connection dropped (or the server stopped answering), some may have been written already, and some only in part.", "If you import again with Skip, keys written only in part are taken as already imported and not completed;", "If you generate again without “Overwrite existing keys with the same name”, keys written only in part are skipped as already there and not completed;"],
  ] as const)("%s: a connection that dropped while a batch of keys was being written: what may have become of it, and where the old values are", async (lang, replaced, backup, none, skipped, importAgain, generateAgain) => {
    today();
    setDict(lang, lang === "zh" ? zh : (en as never));
    const where = backup.replace("{time}", "12:01:05");
    const imported = await failed({ partBatch: { replace: true }, before });
    expect(imported).toContain("Connection reset by peer (os error 54)");
    expect(imported).toContain(replaced);
    expect(imported).toContain(where);
    expect(imported.indexOf(where)).toBeGreaterThan(imported.indexOf(replaced));
    // No backup of the import: where the old values are isn't said.
    const unbacked = await failed({ partBatch: { replace: true } });
    expect(unbacked).toContain(replaced);
    expect(unbacked).not.toContain(where.slice(0, 12));
    // Test data has no backup: said so.
    const gen = await failed({ partBatch: { replace: true } }, "datagen");
    expect(gen).toContain(replaced);
    expect(gen).toContain(none);
    // Keys that were there skipped: nothing was deleted; what doing it again that way would leave.
    const skip = await failed({ partBatch: { replace: false } });
    expect(skip).toContain(skipped);
    expect(skip).toContain(importAgain);
    expect(skip).not.toContain(replaced);
    const skipGen = await failed({ partBatch: { replace: false } }, "datagen");
    expect(skipGen).toContain(generateAgain);
    expect(skipGen).not.toContain(importAgain);
    // Any other error: as before.
    const other = await failed(undefined);
    expect(other).toContain("Connection reset by peer (os error 54)");
    for (const s of [replaced, skipped, none]) expect(other).not.toContain(s);
  });

  it.each([
    ["zh", "导入了 1 个 key，用时不到 1 秒，1 个可能只写了一部分，3 个没了（原来的删掉了，新的没写进去）"],
    ["en", "Imported 1 key in under 1 s, 1 may be only partly written, 3 gone (the old value deleted, the new one not written)"],
  ] as const)("%s: maybe written in part and gone, after the time", async (lang, headline) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const html = await done({ rows: 1, skipped: 0, partly: 1, lost: 3, elapsedMs: 10, files: [], notes: [] });
    expect(text(html)).toContain(headline);
    expect(yellow(html)).toBe(true);
  });

  it.each([
    ["zh", "导入了 1 个 key，跳过 1 个 key，用时不到 1 秒", "生成了 165 个 key，跳过 2 个 key，用时不到 1 秒"],
    ["en", "Imported 1 key, skipped 1 key in under 1 s", "Generated 165 keys, skipped 2 keys in under 1 s"],
  ] as const)("%s: only skipped keys: green, as before", async (lang, one, many) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const html = await done({ rows: 1, skipped: 1, elapsedMs: 10, files: [], notes: [] });
    expect(text(html)).toContain(one);
    expect(green(html)).toBe(true);
    expect(text(await done({ rows: 165, skipped: 2, elapsedMs: 10, files: [], notes: [] }, "datagen"))).toContain(many);
  });

  it("without anything gone wrong the card is the one a job counting keys showed before", async () => {
    setDict("zh", zh);
    const summary = { rows: 165, skipped: 2, elapsedMs: 10, files: [], notes: ["n1"] };
    const before = await render({ unit: tr("redis.keysInline"), done: { jobId: "j", ok: true, cancelled: false, summary, error: null } });
    expect(await done(summary)).toBe(before);
    expect(before).toContain('<span>导入了 <b class="font-semibold tabular-nums">165</b> 个 key<span class="text-warning">，跳过 2 个 key</span><span class="text-muted-foreground">，用时不到 1 秒</span></span>');
    expect(green(before)).toBe(true);
    // Other jobs: rows, as before.
    const csv = await render({ done: { jobId: "j", ok: true, cancelled: false, summary: { rows: 10, skipped: 2, elapsedMs: 10, files: [], notes: [] }, error: null } });
    expect(text(csv)).toContain("导入了 10 行，跳过 2 行，用时不到 1 秒");
    expect(green(csv)).toBe(true);
  });

  it.each([
    ["zh", "跳过 2", "出错 3"],
    ["en", "2 skipped", "3 failed"],
  ] as const)("%s: while it runs, keys that went wrong aren't called skipped", async (lang, skipped, failed) => {
    setDict(lang, lang === "zh" ? zh : (en as never));
    const gen = text(await running({ skipped: 2, errors: 3 }, "datagen"));
    expect(gen).toContain(skipped);
    expect(gen).toContain(failed);
    const imp = text(await running({ errors: 3 }, "import"));
    expect(imp).toContain(failed);
    expect(imp).not.toContain(tr("transfer.errorsSkipped", { errors: "3" }));
    // Only skipped keys: as before.
    expect(text(await running({ skipped: 2 }, "datagen"))).not.toContain(failed);
  });
});
