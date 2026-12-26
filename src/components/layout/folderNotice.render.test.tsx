// @vitest-environment node
// `backups` or `agent` as a link, or a file at the top that is a
// link, is named in plain words and asked about, also when nothing had to be closed.
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, describe, expect, it, vi } from "vitest";

import { FolderNotice, type View } from "@/components/layout/FolderBanner";
import en from "@/i18n/en";
import zh from "@/i18n/zh";
import { setDict } from "@/i18n";

vi.mock("@tauri-apps/api/core", () => ({ invoke: () => Promise.resolve(null) }));
afterAll(() => setDict("zh", zh));

const view = (v: Partial<View>): View => ({ state: "unconfirmed", folder: "", links: [], unlinked: [], unused: [], linked_files: [], ...v });
const text = (v: View) => renderToStaticMarkup(<FolderNotice view={v} error={null} onConfirm={() => {}} />).replace(/<[^>]+>/g, " ");

describe("links the app doesn't go through", () => {
  it.each([["zh", zh], ["en", en]] as const)("are named with what that means, and held until checked (%s)", (lang, dict) => {
    setDict(lang, dict);
    const t = text(view({ unused: [String.raw`C:\Users\a\AppData\Roaming\x\backups`], linked_files: [String.raw`C:\Users\a\AppData\Roaming\x\schedules.json`] }));
    expect(t).toContain(dict.win.folderLinksTitle);
    expect(t).not.toContain(dict.win.folderTitle);
    // 1.17.0: the title ends with a full stop, then the text goes on.
    const raw = renderToStaticMarkup(<FolderNotice view={view({ unused: ["x"] })} error={null} onConfirm={() => {}} />);
    expect(raw).toContain(`${dict.win.folderLinksTitle}</span>${dict.win.folderTitleEnd}`);
    expect(dict.win.folderTitleEnd).toBe(lang === "zh" ? "。" : ". ");
    expect(t).toContain(String.raw`C:\Users\a\AppData\Roaming\x\backups`);
    expect(t).toContain(String.raw`C:\Users\a\AppData\Roaming\x\schedules.json`);
    expect(t).toContain(lang === "zh" ? "要备份，请先退出 DBCubby，再把它们改回普通文件夹" : "quit DBCubby first, then make them ordinary folders again");
    expect(t).toContain(lang === "zh" ? "照常读写它们指向的文件" : "reads and writes the files they point to");
    // How to make sure (recheck "later" 4), in steps anybody can follow.
    expect(t).toContain(lang === "zh" ? "右键选「属性」" : "right-click it and choose Properties");
    expect(t).toContain(lang === "zh" ? "替换掉箭头前面的链接" : "replace the link before the arrow");
    expect(t).toContain(dict.win.folderHeld);
    expect(t).toContain(dict.win.folderConfirm);
  });

  it("go with what was closed", () => {
    setDict("en", en);
    const t = text(view({ folder: String.raw`D:\moved`, unused: [String.raw`D:\moved\agent`] }));
    expect(t).toContain(en.win.folderTitle);
    expect(t).toContain(String.raw`D:\moved\agent`);
    expect(t).not.toContain(en.win.folderHeld);
  });
});
