// 1.18.0: what the update window and the line above the tabs say and offer in each state, in
// both languages; and that nothing in the notes becomes HTML or a link.
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, expect, it } from "vitest";

import { UpdateContents } from "@/components/update/UpdateDialog";
import { UpdateLines } from "@/components/update/UpdateBanner";
import { UpdateSettingView } from "@/components/settings/SettingsDialog";
import { setDict } from "@/i18n";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { updateShown, type UpdateView } from "@/lib/update";

afterEach(() => setDict("zh", zh));

const base: UpdateView = { enabled: true, test: false, version: "1.18.0", auto: true, lastChecked: null, phase: "idle", got: 0, found: null, offer: false, latest: null, problem: null, blocked: null, outcome: null };
const found = { version: "1.19.0", date: "2027-01-10", notes: [{ bullet: false, text: "新功能" }, { bullet: true, text: "一" }, { bullet: true, text: "二" }], size: 13_900_000, skipped: false };
const show = (v: Partial<UpdateView>, error: string | null = null) => renderToStaticMarkup(<UpdateContents view={{ ...base, ...v }} error={error} Title="h2" Description="p" />);
const line = (v: Partial<UpdateView>) => renderToStaticMarkup(<UpdateLines view={{ ...base, ...v }} />);
const buttons = (html: string) => [...html.matchAll(/data-testid="update-(\w+)"/g)].map((m) => m[1]).filter((x) => !["notes", "trouble", "banner"].includes(x));

it("offers a version with its notes, and three ways to answer", () => {
  const html = show({ found, offer: true });
  expect(html).toContain("DBCubby 1.19.0 可以更新了");
  expect(html).toContain("现在是 1.18.0。新版本在 2027-01-10 发布，下载大小 13.9 MB。");
  expect(html).toMatch(/新功能<\/p><ul[^>]*><li>一<\/li><li>二<\/li><\/ul>/);
  expect(buttons(html)).toEqual(["skip", "later", "download"]);
});

it("shows notes as text only", () => {
  const notes = [{ bullet: true, text: '<img src=x onerror="alert(1)"><a href="https://example.com">x</a> [y](https://example.com)' }];
  const html = show({ found: { ...found, notes } });
  expect(html).not.toMatch(/<(img|a)\b/);
  expect(html).toContain("&lt;img src=x onerror=&quot;alert(1)&quot;&gt;");
  expect(show({ found: { ...found, notes: [] } })).toContain("这个版本没有写更新说明");
});

it("says what is going on, and lets go of nothing half done", () => {
  expect(buttons(show({ phase: "checking" }))).toEqual([]);
  const l = show({ latest: { version: "1.17.0", date: "2026-12-10" } });
  expect(l).toContain("已经是最新版本");
  expect(l).toContain("现在是 DBCubby 1.18.0。GitHub 上最新的是 1.17.0（2026-12-10）。");
  expect(buttons(l)).toEqual([]);
  const d = show({ found, phase: "downloading", got: 6_950_000 });
  expect(d).toContain('aria-valuenow="50"');
  expect(d).toContain("已下载 7.0 MB，共 13.9 MB");
  expect(buttons(d)).toEqual(["cancel"]);
  const r = show({ found, phase: "ready" });
  expect(r).toContain("钥匙串");
  expect(buttons(r)).toEqual(["install"]);
  for (const phase of ["preparing", "prepared", "installing"] as const) expect(show({ found, phase })).not.toContain("<button");
});

it("says why it failed and gives the download page and another try", () => {
  const p = { code: "net", text: "连不上 github.com：refused\n第二行", page: true };
  const c = show({ problem: p });
  expect(c).toContain("没能检查更新");
  expect(c).toContain(p.text);
  expect(buttons(c)).toEqual(["page", "again"]);
  // A development build has nothing to try again.
  expect(buttons(show({ enabled: false, problem: { code: "none", text: "开发版", page: true } }))).toEqual(["page"]);
  expect(buttons(show({ found, problem: p }))).toEqual(["page", "skip", "later", "download"]);
  expect(buttons(show({ found, phase: "ready", problem: { code: "swap", text: "x", page: true } }))).toEqual(["page", "install"]);
  expect(show({}, "command failed")).toContain("command failed");
  expect(buttons(show({}, "command failed"))).toEqual(["page", "again"]);
});

// Whoever put it there may have put a package on that page too.
it("doesn’t send anybody to the download page for what isn’t signed right", () => {
  const p = { code: "refused", text: "签名不对。先不要从下载页安装，过一天再试。", page: false };
  expect(show({ problem: p })).toContain("先不要从下载页安装");
  expect(buttons(show({ problem: p }))).toEqual(["again"]);
  expect(buttons(show({ found, problem: p }))).toEqual(["skip", "later", "download"]);
  expect(buttons(show({ found, phase: "ready", problem: p }))).toEqual(["install"]);
});

it("doesn’t offer to download what can’t be installed here", () => {
  const html = show({ found, blocked: { code: "place", text: "先拖到“应用程序”", page: true } });
  expect(html).toContain("先拖到“应用程序”");
  expect(buttons(html)).toEqual(["page", "later"]);
});

it("a version that was skipped says so and can still be had", () => {
  const html = show({ found: { ...found, skipped: true } });
  expect(html).toContain("你跳过了这个版本");
  expect(buttons(html)).toEqual(["later", "download"]);
});

it("a test build says it is one", () => {
  expect(show({ test: true, found })).toContain("更新测试版");
  expect(show({ found })).not.toContain("更新测试版");
});

it("the line above the tabs: only when there is something to say", () => {
  expect(updateShown(null)).toBe(false);
  expect(updateShown(base)).toBe(false);
  // Found by asking, but put off or skipped; a failure: nothing of its own accord.
  expect(updateShown({ ...base, found })).toBe(false);
  expect(updateShown({ ...base, problem: { code: "net", text: "x", page: true } })).toBe(false);
  expect(updateShown({ ...base, found, offer: true })).toBe(true);
  expect(updateShown({ ...base, found, phase: "ready" })).toBe(true);
  expect(line({ found, offer: true })).toContain("DBCubby 1.19.0 可以更新了");
  expect(line({ found, phase: "downloading", got: 13_900_000 / 4 })).toContain("（25%）");
  expect(line({ found, phase: "ready" })).toContain("还没有安装");
  expect(line({ outcome: { installed: true, to: "1.19.0", why: null } })).toContain("已经更新到 1.19.0");
  const failed = line({ outcome: { installed: false, to: "1.19.0", why: "安装没有做完。" } });
  expect(failed).toContain("DBCubby 1.19.0 没有装上，现在还是 1.18.0。安装没有做完。");
  expect(failed).toContain("打开下载页");
});

it("the same in English", () => {
  setDict("en", en);
  const html = show({ found, offer: true }) + show({ latest: { version: "1.18.0", date: "2027-01-10" } }) + show({ found, phase: "ready" }) + line({ found, offer: true }) + renderToStaticMarkup(<UpdateSettingView view={{ ...base, lastChecked: 1 }} />);
  expect(html).toContain("DBCubby 1.19.0 is available");
  expect(html.replace(/新功能|一|二/g, "")).not.toMatch(/[\u4e00-\u9fff]/);
});

it("settings: the switch, what is sent, when it last looked", () => {
  const set = (v: Partial<UpdateView>) => renderToStaticMarkup(<UpdateSettingView view={{ ...base, ...v }} />);
  expect(set({})).toMatch(/data-testid="update-auto"[^>]*checked/);
  expect(set({ auto: false })).not.toMatch(/checked/);
  expect(set({})).toContain("IP 地址");
  expect(set({})).toContain("还没有检查过");
  expect(set({ lastChecked: Date.UTC(2027, 0, 10) })).toContain("2027");
  // No key, no switch: the button says why there are no updates.
  const dev = set({ enabled: false });
  expect(dev).not.toContain("update-auto");
  expect(dev).toContain("开发版");
});
