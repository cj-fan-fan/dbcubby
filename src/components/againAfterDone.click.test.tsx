// @vitest-environment happy-dom
// Two buttons that do something once and say how it went, and stay where they were: 用现在的密钥打开
// on the backups page (moves the backups set aside that the current key opens back) and 从注释导入
// in the database notes (fills empty notes from the database's comments). Clicked again at once,
// the second click found nothing left to do and said so over what the first one did ("none of
// them opens with the current key" right after backups were moved back). Now the second click of
// a double-click is held for a moment after it is done, and 从注释导入 is greyed while it runs (on
// a server far away a double-click used to run it twice).
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { button, click, fakeClock, keyClick, mount, settle, unmountAll, wait } from "@/test/clicks";

/** The backend: what each command answers (null when not listed), and every call made. */
const backend = vi.hoisted(() => ({
  calls: [] as string[],
  answers: {} as Record<string, () => unknown>,
}));
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string) => {
    backend.calls.push(cmd);
    return backend.answers[cmd] ? backend.answers[cmd]() : null;
  }),
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
const called = (cmd: string) => backend.calls.filter((c) => c === cmd).length;

import { setDict } from "@/i18n";
import zh from "@/i18n/zh";
import { useConnections } from "@/stores/connections";

beforeEach(() => {
  fakeClock();
  setDict("zh", zh);
  backend.calls = [];
  backend.answers = {};
});
afterEach(() => {
  unmountAll();
  vi.useRealTimers();
});

const says = (box: HTMLElement, text: string) => (box.textContent ?? "").includes(text);

describe("done at once, clicked again at once", () => {
  it("the backups page: 用现在的密钥打开 moves them once; a click a second later tries again", async () => {
    let moved = 2;
    backend.answers.backup_key_state = () => ({ lost: false, setAside: [{ name: "2026-12-20-old", atMs: 0, bytes: 2048, files: 3 }] });
    backend.answers.backup_recover_set_aside = () => {
      const r = { moved, kept: 1 };
      moved = 0;
      return r;
    };
    const { KeyPanel } = await import("@/components/backup/KeyPanel");
    const { box } = mount(<KeyPanel onError={() => {}} />);
    await settle();
    click(button("用现在的密钥打开", box));
    await settle();
    expect(called("backup_recover_set_aside")).toBe(1);
    expect(says(box, "搬回来 2 份备份，1 份用现在的密钥打不开，留在原处")).toBe(true);
    // The second click of the double-click, and one half a second later: nothing.
    wait(150);
    click(button("用现在的密钥打开", box), 2);
    await settle();
    wait(400);
    click(button("用现在的密钥打开", box));
    await settle();
    expect(called("backup_recover_set_aside")).toBe(1);
    expect(says(box, "搬回来 2 份备份")).toBe(true);
    wait(1000);
    click(button("用现在的密钥打开", box));
    await settle();
    expect(called("backup_recover_set_aside")).toBe(2);
    expect(says(box, "用现在的密钥一份也打不开，都留在原处")).toBe(true);
  });

  it("the backups page: Return or Space on it tries again at once", async () => {
    backend.answers.backup_key_state = () => ({ lost: false, setAside: [{ name: "2026-12-20-old", atMs: 0, bytes: 2048, files: 3 }] });
    backend.answers.backup_recover_set_aside = () => ({ moved: 0, kept: 1 });
    const { KeyPanel } = await import("@/components/backup/KeyPanel");
    const { box } = mount(<KeyPanel onError={() => {}} />);
    await settle();
    click(button("用现在的密钥打开", box));
    await settle();
    keyClick(button("用现在的密钥打开", box));
    await settle();
    expect(called("backup_recover_set_aside")).toBe(2);
  });

  it("the database notes: 从注释导入 is greyed while it runs, fills once, and a click a second later runs it again", async () => {
    useConnections.setState({ configs: [{ id: "c1", name: "shop", kind: "postgres", environment: "dev", host: "far.example", savePassword: false }], status: { c1: { state: "idle" } } } as never);
    let open = () => {};
    let filled = 3;
    backend.answers.notes_import_comments = () =>
      new Promise((resolve) => {
        open = () => {
          resolve(filled);
          filled = 0;
        };
      });
    const NotesTabView = (await import("@/components/notes/NotesTabView")).default;
    const tab = { id: "n1", kind: "notes", connId: "c1", title: "笔记", database: "shop", focus: null, focusNonce: 0, busy: false, status: null };
    const { box } = mount(<NotesTabView tab={tab as never} active />);
    await settle();
    click(button("从注释导入", box));
    await settle();
    expect(button("从注释导入", box).disabled).toBe(true);
    // While the server reads the comments: the second click of a double-click does nothing.
    wait(150);
    click(button("从注释导入", box), 2);
    await settle();
    expect(called("notes_import_comments")).toBe(1);
    open();
    await settle();
    expect(button("从注释导入", box).disabled).toBe(false);
    expect(says(box, "从库里的注释补上了 3 项空着的说明")).toBe(true);
    // Done at once: a click right after doesn't run it again and say there was nothing to fill.
    wait(150);
    click(button("从注释导入", box), 2);
    await settle();
    expect(called("notes_import_comments")).toBe(1);
    expect(says(box, "从库里的注释补上了 3 项空着的说明")).toBe(true);
    wait(1000);
    click(button("从注释导入", box));
    await settle();
    open();
    await settle();
    expect(called("notes_import_comments")).toBe(2);
    expect(says(box, "没有可补的：有注释的地方都已经写了说明")).toBe(true);
  });
});
