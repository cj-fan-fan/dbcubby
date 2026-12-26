// @vitest-environment happy-dom
// A question can follow another at once, its main button where the last one's was: a dangerous
// statement and then production, a backup that failed after 执行, the next SQL file stopped on an
// error, unsaved changes and then the open transaction (or the statements a save runs, or the
// values of placeholders), one SSH host and then the next. The second click of a double-click
// meant for the first question used to answer the second unread. Now the buttons that go ahead
// let mouse clicks pass for half a second after their question appears; Cancel doesn't wait, nor
// do Return and Space. The press doesn't move the focus either: it stays on Cancel, where the
// second question put it.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { type Browser, button, click, fakeClock, keyClick, mount, setBrowser, settle, unmountAll, wait } from "@/test/clicks";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn(async () => null) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

import BackupDecision from "@/components/backup/BackupDecision";
import { confirmHostKey, HostKeyHost } from "@/components/connection/HostKeyDialog";
import ParamsDialog from "@/components/run/ParamsDialog";
import { showSqlPreview, SqlPreviewHost } from "@/components/tabs/SqlPreviewDialog";
import { chooseTxEnd, TxChoiceHost } from "@/components/tabs/TxChoiceDialog";
import { chooseUnsaved, UnsavedHost } from "@/components/tabs/UnsavedDialog";
import { SqlErrorQuestion } from "@/components/transfer/TransferPanel";
import { confirmAction, ConfirmHost, confirmProdWrite } from "@/components/ui/confirm";
import { setDict } from "@/i18n";
import zh from "@/i18n/zh";
import type { Decision } from "@/lib/backup";
import type { DbError } from "@/lib/types";
import { transferApi, type Question } from "@/lib/transfer";
import { askBackupDecision } from "@/stores/backupAsk";
import { askParams } from "@/stores/paramAsk";
import { useTransfers } from "@/stores/transfers";

beforeEach(() => {
  fakeClock();
  setDict("zh", zh);
});
afterEach(() => {
  unmountAll();
  useTransfers.setState({ questions: [] });
  vi.restoreAllMocks();
  vi.useRealTimers();
});

/** What a promise has come to, once it has (a question answered). */
function watch<T>(p: Promise<T>): { value?: T; done: boolean } {
  const out: { value?: T; done: boolean } = { done: false };
  void p.then((v) => {
    out.value = v;
    out.done = true;
  });
  return out;
}

/** The first question is read and its button clicked; the second question opens right then.
 *  Its button is clicked as the second click of a double-click, and again half a second later:
 *  nothing. A second after it opened, a click answers it. `answer`: the second's answer so far. */
async function doubleClickThrough(first: string, second: string, answered: () => boolean, focused?: string) {
  wait(2000);
  click(button(first));
  await settle();
  wait(150);
  if (focused) expect(document.activeElement).toBe(button(focused));
  click(button(second), 2);
  await settle();
  expect(answered()).toBe(false);
  if (focused) expect(document.activeElement).toBe(button(focused));
  wait(300);
  click(button(second));
  await settle();
  expect(answered()).toBe(false);
  if (focused) expect(document.activeElement).toBe(button(focused));
  wait(600);
  click(button(second));
  await settle();
  expect(answered()).toBe(true);
}

const plan = {
  enabled: true,
  mode: "tables",
  op: "update",
  tables: [{ schema: null, name: "orders", bytes: null, structureOnly: false, cascade: false }],
  notes: [],
  why: null,
  totalBytes: null,
  limitBytes: 200 * 1024 * 1024,
  tooBig: false,
  sizeUnknown: false,
  rowsAvailable: false,
  needsDecision: false,
};
const backupFailed: DbError = { kind: "query", message: "x: disk full", code: "BACKUP_FAILED", data: { backupPlan: plan, cause: "disk full", causeCode: null } };

describe("a question right after another", () => {
  it("shared confirmation: a dangerous statement, then production", async () => {
    mount(<ConfirmHost />);
    let prod: { value?: boolean; done: boolean } = { done: false };
    void confirmAction({ title: "危险语句", message: "m", confirmLabel: "执行", tone: "danger" }).then((ok) => {
      if (ok) prod = watch(confirmProdWrite(true, "这条语句"));
    });
    await settle();
    await doubleClickThrough("执行", "执行", () => prod.done);
    expect(prod.value).toBe(true);
  });

  it("shared confirmation: Return on its button goes ahead at once", async () => {
    mount(<ConfirmHost />);
    const ok = watch(confirmAction({ title: "t", message: "m", confirmLabel: "删除" }));
    await settle();
    keyClick(button("删除"));
    await settle();
    expect(ok).toEqual({ value: true, done: true });
  });

  it("shared confirmation: Cancel isn't held", async () => {
    mount(<ConfirmHost />);
    const ok = watch(confirmAction({ title: "t", message: "m", confirmLabel: "删除" }));
    await settle();
    click(button("取消"));
    await settle();
    expect(ok).toEqual({ value: false, done: true });
  });

  it("a backup that failed after 执行: 不备份，继续", async () => {
    mount(<ConfirmHost />);
    mount(<BackupDecision />);
    let decision: { value?: Decision | null; done: boolean } = { done: false };
    void confirmAction({ title: "危险语句", message: "m", confirmLabel: "执行", tone: "danger" }).then((ok) => {
      if (ok) decision = watch(askBackupDecision(backupFailed));
    });
    await settle();
    await doubleClickThrough("执行", "不备份，继续", () => decision.done);
    expect(decision.value).toBe("skip");
  });

  it("the next SQL file stopped on an error: 不备份，执行这句", async () => {
    const answers: string[] = [];
    vi.spyOn(transferApi, "answer").mockImplementation(async (_job, d) => {
      answers.push(d);
      return true;
    });
    const q = (jobId: string, extra: Partial<Question>): Question => ({
      jobId,
      statement: 3,
      line: 12,
      sql: "UPDATE orders SET n = 1",
      error: { kind: "query", message: "failed", code: "42P01" },
      ...extra,
    });
    useTransfers.setState({
      questions: [q("a", {}), q("b", { withoutBackup: true, error: { kind: "query", message: "can't tell", code: "BACKUP_DECISION" } })],
    });
    mount(<SqlErrorQuestion />);
    await doubleClickThrough("跳过并继续", "不备份，执行这句", () => answers.length === 2);
    expect(answers).toEqual(["skip", "noBackup"]);
  });

  const unsaved = [{ title: "orders", connName: "c1", database: "shop", count: 2, prod: false }];

  it("unsaved changes, then the open transaction: 提交", async () => {
    mount(<UnsavedHost />);
    mount(<TxChoiceHost />);
    let tx: { value?: string; done: boolean } = { done: false };
    const saved = watch(
      chooseUnsaved("关闭标签页", unsaved).then((c) => {
        tx = watch(chooseTxEnd("关闭标签页", [{ title: "q", connName: "c1", database: "shop", statements: 2, startedAt: null, failed: false, prod: true }]));
        return c;
      }),
    );
    await settle();
    await doubleClickThrough("保存", "提交", () => tx.done);
    expect(saved.value).toBe("save");
    expect(tx.value).toBe("commit");
  });

  it("unsaved changes, then the statements the save runs", async () => {
    mount(<UnsavedHost />);
    mount(<SqlPreviewHost />);
    let ok: { value?: boolean; done: boolean } = { done: false };
    void chooseUnsaved("关闭标签页", unsaved).then(() => {
      ok = watch(
        showSqlPreview({
          statements: [{ sql: "DELETE FROM orders WHERE id = 7", op: "delete", change: 0, group: 0 }],
          table: { schema: null, name: "orders" } as never,
          connName: "c1",
          prod: false,
          manual: false,
          confirm: "执行并保存",
        }),
      );
    });
    await settle();
    await doubleClickThrough("保存", "执行并保存", () => ok.done);
    expect(ok.value).toBe(true);
  });

  it("unsaved changes, then the values of placeholders", async () => {
    mount(<UnsavedHost />);
    mount(<ParamsDialog />);
    let values: { value?: unknown; done: boolean } = { done: false };
    void chooseUnsaved("执行语句", unsaved).then(() => {
      values = watch(askParams({ connId: "c1", names: [":id"], statements: ["DELETE FROM orders WHERE id = :id"], initial: { ":id": { type: "number", value: "7" } } }));
    });
    await settle();
    await doubleClickThrough("保存", "执行", () => values.done);
    expect(values.value).toEqual({ ":id": { type: "number", value: "7" } });
  });

  it("one SSH host, then the next (a jump host): 信任并连接", async () => {
    mount(<HostKeyHost />);
    const key = (host: string) => ({ host, port: 22, keyType: "ssh-ed25519", fingerprint: `SHA256:${host}`, token: host, otherKnownTypes: [], appKnownHosts: "~/known_hosts" });
    let second: { value?: boolean; done: boolean } = { done: false };
    void confirmHostKey(key("jump.example")).then((ok) => {
      if (ok) second = watch(confirmHostKey(key("db.example")));
    });
    await settle();
    await doubleClickThrough("信任并连接", "信任并连接", () => second.done);
    expect(second.value).toBe(true);
  });
});

// The second click's press, in both browsers: the focus stays on the second question's Cancel.
describe.each(["webview2", "wkwebview"] as Browser[])("the focus in a question right after another, %s", (browser) => {
  beforeEach(() => setBrowser(browser));

  it("a dangerous statement, then production: the second click on 执行 leaves it on 取消", async () => {
    mount(<ConfirmHost />);
    let prod: { value?: boolean; done: boolean } = { done: false };
    void confirmAction({ title: "危险语句", message: "m", confirmLabel: "执行", tone: "danger" }).then((ok) => {
      if (ok) prod = watch(confirmProdWrite(true, "这条语句"));
    });
    await settle();
    await doubleClickThrough("执行", "执行", () => prod.done, "取消");
  });

  it("a backup that failed after 执行: the second click on 不备份，继续 leaves it on 取消", async () => {
    mount(<ConfirmHost />);
    mount(<BackupDecision />);
    let decision: { value?: Decision | null; done: boolean } = { done: false };
    void confirmAction({ title: "危险语句", message: "m", confirmLabel: "执行", tone: "danger" }).then((ok) => {
      if (ok) decision = watch(askBackupDecision(backupFailed));
    });
    await settle();
    await doubleClickThrough("执行", "不备份，继续", () => decision.done, "取消");
  });
});
